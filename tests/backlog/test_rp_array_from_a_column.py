"""An array built from a column is priced (RP-1818).

`ARRAY[b, 1]` reading the row is an ArrayExpr, which `cost_qual_eval_walker`
charges nothing over its elements, so `t = ARRAY[b, 1]` costs its one
comparison a row, `ARRAY[(b + 1), 1]` the `+` too. With the relation on both
sides `get_restriction_variable` finds no constant, so `eqsel` is
`DEFAULT_EQ_SEL`, `neqsel` its complement and `scalarineqsel`
`DEFAULT_INEQ_SEL`. An equality of two such sides joins an equivalence class
of its own (`process_equivalence`), put back after the other clauses
(`generate_base_implied_equalities`): `t = ARRAY[b, 1] AND b < 100` prints
`b < 100` first. A literal element meets the others' type as
`select_common_type` resolves it, folded into the constant (`ARRAY[d,
'2'::bigint]` over a bigint `d`).

Every plan was measured on a private, freshly initdb'd PostgreSQL 15.20
cluster (`--locale=C.UTF-8`) with `_SETUP`'s tables (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1818_array_from_a_column"

_SETUP = [
    "create table a (t int[], b int)",
    "create index a_t on a(t)",
    "insert into a select array[i%100, 1], i from generate_series(1, 2000) i",
    "analyze a",
    "create table s (u text[], c text, d int8, e int8[])",
    "insert into s select array['x' || (i%50), 'y'], 'x' || i, i, array[i, 2]"
    " from generate_series(1, 1000) i",
    "create index s_c on s(c)",
    "analyze s",
    "create table k (b int primary key, w int)",
    "insert into k select i, i from generate_series(1, 500) i",
    "analyze k",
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


PLANS = [
    (
        "select b from a where t = array[b, 1]",
        ["Seq Scan on a  (cost=0.00..42.00 rows=10 width=4)", "  Filter: (t = ARRAY[b, 1])"],
    ),
    (
        "select b from a where t = array[b, b]",
        ["Seq Scan on a  (cost=0.00..42.00 rows=10 width=4)", "  Filter: (t = ARRAY[b, b])"],
    ),
    (
        "select b from a where t <> array[b, 1]",
        ["Seq Scan on a  (cost=0.00..42.00 rows=1990 width=4)", "  Filter: (t <> ARRAY[b, 1])"],
    ),
    (
        "select b from a where t < array[b, 1]",
        ["Seq Scan on a  (cost=0.00..42.00 rows=667 width=4)", "  Filter: (t < ARRAY[b, 1])"],
    ),
    (
        "select b from a where array[b, 1] = t",
        ["Seq Scan on a  (cost=0.00..42.00 rows=10 width=4)", "  Filter: (ARRAY[b, 1] = t)"],
    ),
    (
        "select * from a where t = array[b, 1] and b < 100",
        [
            "Seq Scan on a  (cost=0.00..47.00 rows=1 width=33)",
            "  Filter: ((b < 100) AND (t = ARRAY[b, 1]))",
        ],
    ),
    (
        "select b from a where t = array[b+1, 1]",
        ["Seq Scan on a  (cost=0.00..47.00 rows=10 width=4)", "  Filter: (t = ARRAY[(b + 1), 1])"],
    ),
    (
        "select b from a where t = array[1, b] or b = 3",
        [
            "Seq Scan on a  (cost=0.00..47.00 rows=11 width=4)",
            "  Filter: ((t = ARRAY[1, b]) OR (b = 3))",
        ],
    ),
    (
        "select * from s where u = array[c, 'y']",
        [
            "Seq Scan on s  (cost=0.00..28.50 rows=5 width=86)",
            "  Filter: (u = ARRAY[c, 'y'::text])",
        ],
    ),
    (
        "select * from s where u = array['y', c]",
        [
            "Seq Scan on s  (cost=0.00..28.50 rows=5 width=86)",
            "  Filter: (u = ARRAY['y'::text, c])",
        ],
    ),
    (
        "select * from s where u <> array[c, c]",
        ["Seq Scan on s  (cost=0.00..28.50 rows=995 width=86)", "  Filter: (u <> ARRAY[c, c])"],
    ),
    (
        "select * from s where e = array[d, 2]",
        [
            "Seq Scan on s  (cost=0.00..28.50 rows=5 width=86)",
            "  Filter: (e = ARRAY[d, '2'::bigint])",
        ],
    ),
    (
        "select * from s where e = array[d, 2::int8]",
        [
            "Seq Scan on s  (cost=0.00..28.50 rows=5 width=86)",
            "  Filter: (e = ARRAY[d, '2'::bigint])",
        ],
    ),
    (
        "select * from s where u = array[c, 'y'] and c = 'x5'",
        [
            "Index Scan using s_c on s  (cost=0.28..8.29 rows=1 width=86)",
            "  Index Cond: (c = 'x5'::text)",
            "  Filter: (u = ARRAY[c, 'y'::text])",
        ],
    ),
    (
        "select * from s where u = array[c, 'y'] and c > 'x5'",
        [
            "Seq Scan on s  (cost=0.00..31.00 rows=3 width=86)",
            "  Filter: ((c > 'x5'::text) AND (u = ARRAY[c, 'y'::text]))",
        ],
    ),
    (
        "select * from s where u >= array[upper(c), 'y']",
        [
            "Seq Scan on s  (cost=0.00..31.00 rows=333 width=86)",
            "  Filter: (u >= ARRAY[upper(c), 'y'::text])",
        ],
    ),
    (
        "select * from a where t = array[b, 1] or t = array[b, 2]",
        [
            "Seq Scan on a  (cost=0.00..47.00 rows=20 width=33)",
            "  Filter: ((t = ARRAY[b, 1]) OR (t = ARRAY[b, 2]))",
        ],
    ),
    (
        "select * from a join k on a.b = k.b where a.t = array[a.b, 1]",
        [
            "Hash Join  (cost=42.12..52.02 rows=2 width=41)",
            "  Hash Cond: (k.b = a.b)",
            "  ->  Seq Scan on k  (cost=0.00..8.00 rows=500 width=8)",
            "  ->  Hash  (cost=42.00..42.00 rows=10 width=33)",
            "        ->  Seq Scan on a  (cost=0.00..42.00 rows=10 width=33)",
            "              Filter: (t = ARRAY[b, 1])",
        ],
    ),
    (
        "select count(*) from a where t = array[b, 1]",
        [
            "Aggregate  (cost=42.02..42.03 rows=1 width=8)",
            "  ->  Seq Scan on a  (cost=0.00..42.00 rows=10 width=0)",
            "        Filter: (t = ARRAY[b, 1])",
        ],
    ),
    (
        "select b from a where t = array[b, 1] order by b limit 5",
        [
            "Limit  (cost=42.17..42.18 rows=5 width=4)",
            "  ->  Sort  (cost=42.17..42.19 rows=10 width=4)",
            "        Sort Key: b",
            "        ->  Seq Scan on a  (cost=0.00..42.00 rows=10 width=4)",
            "              Filter: (t = ARRAY[b, 1])",
        ],
    ),
    (
        "select * from a where array[b, 1] = array[1, b]",
        [
            "Seq Scan on a  (cost=0.00..42.00 rows=10 width=33)",
            "  Filter: (ARRAY[b, 1] = ARRAY[1, b])",
        ],
    ),
]


@pytest.mark.backlog_fixed("RP-1818")
@pytest.mark.parametrize("query, expected", PLANS)
def test_an_array_built_from_a_column_is_priced(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected
