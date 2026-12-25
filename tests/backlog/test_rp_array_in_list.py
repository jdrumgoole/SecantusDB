"""An IN list over an array column is the OR of its comparisons (RP-1816).

`transformAExprIn` builds a ScalarArrayOpExpr only over the members' array
type, and an array type has none (`get_array_type` of `integer[]` is
invalid), so `t IN (a, b)` is `t = a OR t = b` (`make_op` each), `t NOT IN
(a, b)` is `t <> a AND t <> b`, and one member is its comparison alone. An
OR of indexed comparisons is a BitmapOr with an arm per member, where the
list was one Bitmap Index Scan with the OR as its Index Cond; a NULL
member's comparison folds as the written OR's does. EXPLAIN's statement is
rewritten so, before anything reads it.

Every plan and row was measured on a private, freshly initdb'd PostgreSQL
15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s tables (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1816_array_in_list"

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
        "select b from a where t in (array[1, 1], array[2, 1])",
        [
            "Bitmap Heap Scan on a  (cost=8.88..26.48 rows=40 width=4)",
            "  Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]))",
            "  ->  BitmapOr  (cost=8.88..8.88 rows=40 width=0)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{2,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t in (array[1, 1])",
        [
            "Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=4)",
            "  Recheck Cond: (t = '{1,1}'::integer[])",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t not in (array[1, 1], array[2, 1])",
        [
            "Seq Scan on a  (cost=0.00..47.00 rows=1960 width=4)",
            "  Filter: ((t <> '{1,1}'::integer[]) AND (t <> '{2,1}'::integer[]))",
        ],
    ),
    (
        "select b from a where t in (array[1, 1], array[2, 1], array[3, 1])",
        [
            "Bitmap Heap Scan on a  (cost=13.33..31.38 rows=59 width=4)",
            "  Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]) OR (t = "
            "'{3,1}'::integer[]))",
            "  ->  BitmapOr  (cost=13.33..13.33 rows=60 width=0)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{2,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{3,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t in (array[1, 1], null)",
        [
            "Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=4)",
            "  Recheck Cond: (t = '{1,1}'::integer[])",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t not in (array[1, 1], null)",
        ["Result  (cost=0.00..0.00 rows=0 width=0)", "  One-Time Filter: false"],
    ),
    (
        "select b from a where t in (array[1, 1], array[2, 1]) and b < 500",
        [
            "Bitmap Heap Scan on a  (cost=8.86..26.56 rows=10 width=4)",
            "  Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]))",
            "  Filter: (b < 500)",
            "  ->  BitmapOr  (cost=8.86..8.86 rows=40 width=0)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{2,1}'::integer[])",
        ],
    ),
    (
        "select b from x where t in (array['k1', 'z'], array['k2', 'z'])",
        [
            "Bitmap Heap Scan on x  (cost=9.03..28.93 rows=59 width=4)",
            "  Recheck Cond: ((t = '{k1,z}'::text[]) OR (t = '{k2,z}'::text[]))",
            "  ->  BitmapOr  (cost=9.03..9.03 rows=60 width=0)",
            "        ->  Bitmap Index Scan on x_t  (cost=0.00..4.50 rows=30 width=0)",
            "              Index Cond: (t = '{k1,z}'::text[])",
            "        ->  Bitmap Index Scan on x_t  (cost=0.00..4.50 rows=30 width=0)",
            "              Index Cond: (t = '{k2,z}'::text[])",
        ],
    ),
    (
        "select b from x where u in (array[3], array[4])",
        [
            "Seq Scan on x  (cost=0.00..41.50 rows=397 width=4)",
            "  Filter: ((u = '{3}'::integer[]) OR (u = '{4}'::integer[]))",
        ],
    ),
    (
        "select b from a where t in ('{1,1}', '{2,1}')",
        [
            "Bitmap Heap Scan on a  (cost=8.88..26.48 rows=40 width=4)",
            "  Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]))",
            "  ->  BitmapOr  (cost=8.88..8.88 rows=40 width=0)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{2,1}'::integer[])",
        ],
    ),
    (
        "select count(*) from a where t in (array[1, 1], array[2, 1])",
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
        "select b from a where b in (1, 2) and t in (array[1, 1], array[2, 1])",
        [
            "Bitmap Heap Scan on a  (cost=8.86..26.56 rows=1 width=4)",
            "  Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]))",
            "  Filter: (b = ANY ('{1,2}'::integer[]))",
            "  ->  BitmapOr  (cost=8.86..8.86 rows=40 width=0)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{2,1}'::integer[])",
        ],
    ),
    (
        "select b from a where not (t in (array[1, 1], array[2, 1]))",
        [
            "Seq Scan on a  (cost=0.00..47.00 rows=1960 width=4)",
            "  Filter: ((t <> '{1,1}'::integer[]) AND (t <> '{2,1}'::integer[]))",
        ],
    ),
    (
        "select b from a where t in (array[b, 1], array[2, 1])",
        [
            "Seq Scan on a  (cost=0.00..47.00 rows=30 width=4)",
            "  Filter: ((t = ARRAY[b, 1]) OR (t = '{2,1}'::integer[]))",
        ],
    ),
    (
        "select b from a where t in (array[1, 1], array[2, 1]) order by b",
        [
            "Sort  (cost=27.54..27.64 rows=40 width=4)",
            "  Sort Key: b",
            "  ->  Bitmap Heap Scan on a  (cost=8.88..26.48 rows=40 width=4)",
            "        Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]))",
            "        ->  BitmapOr  (cost=8.88..8.88 rows=40 width=0)",
            "              ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "                    Index Cond: (t = '{1,1}'::integer[])",
            "              ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "                    Index Cond: (t = '{2,1}'::integer[])",
        ],
    ),
]

ROWS = [
    ("select count(*) from a where t in (array[1, 1], array[2, 1])", [[40]]),
    ("select count(*) from a where t not in (array[1, 1], array[2, 1])", [[1960]]),
    ("select count(*) from a where t in (array[1, 1], null)", [[20]]),
    ("select count(*) from a where t not in (array[1, 1], null)", [[0]]),
    (
        "select b from a where t in (array[1, 1], array[2, 1]) order by b limit 4",
        [[1], [2], [101], [102]],
    ),
    ("select count(*) from x where u in (array[3], array[4])", [[428]]),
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


@pytest.mark.backlog_fixed("RP-1816")
@pytest.mark.parametrize("query, expected", PLANS)
def test_an_in_list_of_arrays_is_planned_as_its_or(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1816")
@pytest.mark.parametrize("query, expected", ROWS)
def test_an_in_list_of_arrays_returns_postgresqls_rows(
    query: str, expected: list[list[object]], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's rows, a NULL member and NOT IN included."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert [list(r) for r in answer[1]] == expected
