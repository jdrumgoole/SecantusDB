"""A range over a column under an ICU collation is estimated (RP-1806).

An ordering comparison under a column's locale collation compares sort
keys when it runs, a residual no storage filter serves, so EXPLAIN left
it unpriced. PostgreSQL's `scalarineqsel` compares the constant with the
column's most common values, its histogram bounds (sorted in the
collation's order, RP-1500) and its index's ends under that collation, and
places it inside its bin by `convert_string_datum`'s `strxfrm` of the
database's `LC_COLLATE` -- here `C`, the bytes. EXPLAIN now estimates it
so, and plans PostgreSQL's Bitmap Heap Scan over the column's index.

Every plan and row was measured on a private, freshly initdb'd PostgreSQL
15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s tables (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1806_icu_range"

_SETUP = [
    'create table icu (t text collate "en-x-icu", b int) with (autovacuum_enabled = off)',
    "create index icu_t on icu(t)",
    "insert into icu select 'x'||(i%100), i from generate_series(1, 2000) i",
    "insert into icu select v, 0 from unnest(array['a','B','b','A','é','e','E','ä','Z','z']) v,"
    " generate_series(1, 3)",
    "analyze icu",
    'create table icu2 (t varchar(10) collate "und-x-icu", b int) with (autovacuum_enabled = off)',
    "insert into icu2 select chr(65 + i%26) || i, i from generate_series(1, 3000) i",
    "insert into icu2 select lower(chr(65 + i%26)) || i, i from generate_series(1, 1000) i",
    "create index icu2_t on icu2(t)",
    "analyze icu2",
]

PLANS = [
    (
        "select b from icu where t < 'b'",
        [
            "Bitmap Heap Scan on icu  (cost=4.32..12.38 rows=5 width=4)",
            "  Recheck Cond: (t < 'b'::text)",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.31 rows=5 width=0)",
            "        Index Cond: (t < 'b'::text)",
        ],
    ),
    (
        "select b from icu where t > 'x5'",
        ["Seq Scan on icu  (cost=0.00..34.38 rows=1085 width=4)", "  Filter: (t > 'x5'::text)"],
    ),
    (
        "select b from icu where t <= 'B'",
        [
            "Bitmap Heap Scan on icu  (cost=4.38..13.91 rows=13 width=4)",
            "  Recheck Cond: (t <= 'B'::text)",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.38 rows=13 width=0)",
            "        Index Cond: (t <= 'B'::text)",
        ],
    ),
    (
        "select b from icu where t >= 'e' and t < 'x2'",
        [
            "Bitmap Heap Scan on icu  (cost=6.82..19.54 rows=248 width=4)",
            "  Recheck Cond: ((t >= 'e'::text) AND (t < 'x2'::text))",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..6.76 rows=248 width=0)",
            "        Index Cond: ((t >= 'e'::text) AND (t < 'x2'::text))",
        ],
    ),
    (
        "select b from icu where t between 'a' and 'Z'",
        [
            "Seq Scan on icu  (cost=0.00..39.45 rows=2030 width=4)",
            "  Filter: ((t >= 'a'::text) AND (t <= 'Z'::text))",
        ],
    ),
    (
        "select b from icu where t < 'b' collate \"C\"",
        [
            "Seq Scan on icu  (cost=0.00..34.38 rows=15 width=4)",
            "  Filter: (t < 'b'::text COLLATE \"C\")",
        ],
    ),
    (
        "select b from icu where t = 'b'",
        [
            "Bitmap Heap Scan on icu  (cost=4.30..11.14 rows=3 width=4)",
            "  Recheck Cond: (t = 'b'::text)",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.30 rows=3 width=0)",
            "        Index Cond: (t = 'b'::text)",
        ],
    ),
    (
        "select b from icu where t > 'é'",
        ["Seq Scan on icu  (cost=0.00..34.38 rows=2005 width=4)", "  Filter: (t > 'é'::text)"],
    ),
    (
        "select b from icu where 'b' > t",
        [
            "Bitmap Heap Scan on icu  (cost=4.32..12.38 rows=5 width=4)",
            "  Recheck Cond: ('b'::text > t)",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.31 rows=5 width=0)",
            "        Index Cond: (t < 'b'::text)",
        ],
    ),
    (
        "select b from icu where t < 'b' and b > 5",
        [
            "Bitmap Heap Scan on icu  (cost=4.32..12.39 rows=5 width=4)",
            "  Recheck Cond: (t < 'b'::text)",
            "  Filter: (b > 5)",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.31 rows=5 width=0)",
            "        Index Cond: (t < 'b'::text)",
        ],
    ),
    (
        "select b from icu where t < 'b'::text",
        [
            "Bitmap Heap Scan on icu  (cost=4.32..12.38 rows=5 width=4)",
            "  Recheck Cond: (t < 'b'::text)",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.31 rows=5 width=0)",
            "        Index Cond: (t < 'b'::text)",
        ],
    ),
    (
        "select b from icu where t < 'b'::varchar",
        [
            "Bitmap Heap Scan on icu  (cost=4.32..12.38 rows=5 width=4)",
            "  Recheck Cond: (t < 'b'::text)",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.31 rows=5 width=0)",
            "        Index Cond: (t < 'b'::text)",
        ],
    ),
    (
        "select b from icu where t <= 'Z' and t >= 'z'",
        [
            "Bitmap Heap Scan on icu  (cost=4.36..13.78 rows=8 width=4)",
            "  Recheck Cond: ((t <= 'Z'::text) AND (t >= 'z'::text))",
            "  ->  Bitmap Index Scan on icu_t  (cost=0.00..4.36 rows=8 width=0)",
            "        Index Cond: ((t <= 'Z'::text) AND (t >= 'z'::text))",
        ],
    ),
    (
        "select b from icu where t < 'b' or b = 3",
        [
            "Seq Scan on icu  (cost=0.00..39.45 rows=6 width=4)",
            "  Filter: ((t < 'b'::text) OR (b = 3))",
        ],
    ),
    (
        "select b from icu where t not between 'b' and 'x'",
        [
            "Seq Scan on icu  (cost=0.00..39.45 rows=2005 width=4)",
            "  Filter: ((t < 'b'::text) OR (t > 'x'::text))",
        ],
    ),
    (
        "select t, count(*) from icu where t < 'e' group by t",
        [
            "HashAggregate  (cost=14.00..14.13 rows=13 width=11)",
            "  Group Key: t",
            "  ->  Bitmap Heap Scan on icu  (cost=4.39..13.93 rows=14 width=3)",
            "        Recheck Cond: (t < 'e'::text)",
            "        ->  Bitmap Index Scan on icu_t  (cost=0.00..4.38 rows=14 width=0)",
            "              Index Cond: (t < 'e'::text)",
        ],
    ),
    (
        "select b from icu2 where t < 'b'",
        [
            "Bitmap Heap Scan on icu2  (cost=5.36..29.09 rows=139 width=4)",
            "  Recheck Cond: ((t)::text < 'b'::text)",
            "  ->  Bitmap Index Scan on icu2_t  (cost=0.00..5.32 rows=139 width=0)",
            "        Index Cond: ((t)::text < 'b'::text)",
        ],
    ),
    (
        "select b from icu2 where t between 'B' and 'c'",
        [
            "Bitmap Heap Scan on icu2  (cost=6.14..30.85 rows=181 width=4)",
            "  Recheck Cond: (((t)::text >= 'B'::text) AND ((t)::text <= 'c'::text))",
            "  ->  Bitmap Index Scan on icu2_t  (cost=0.00..6.09 rows=181 width=0)",
            "        Index Cond: (((t)::text >= 'B'::text) AND ((t)::text <= 'c'::text))",
        ],
    ),
    (
        "select b from icu2 where t > 'Y'",
        [
            "Bitmap Heap Scan on icu2  (cost=10.75..36.74 rows=319 width=4)",
            "  Recheck Cond: ((t)::text > 'Y'::text)",
            "  ->  Bitmap Index Scan on icu2_t  (cost=0.00..10.67 rows=319 width=0)",
            "        Index Cond: ((t)::text > 'Y'::text)",
        ],
    ),
]

ROWS = [
    ("select count(*) from icu where t < 'b'", [[9]]),
    ("select count(*) from icu where 'b' > t", [[9]]),
    ("select count(*) from icu where t <= 'B'", [[15]]),
    ("select count(*) from icu2 where t between 'B' and 'c'", [[155]]),
    (
        "select t from icu where t < 'b' order by t, b",
        [["a"], ["a"], ["a"], ["A"], ["A"], ["A"], ["ä"], ["ä"], ["ä"]],
    ),
    (
        'select t from icu where t < \'b\' collate "C" order by t collate "C", b',
        [
            ["A"],
            ["A"],
            ["A"],
            ["B"],
            ["B"],
            ["B"],
            ["E"],
            ["E"],
            ["E"],
            ["Z"],
            ["Z"],
            ["Z"],
            ["a"],
            ["a"],
            ["a"],
        ],
    ),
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


@pytest.mark.backlog_fixed("RP-1806")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_range_under_an_icu_collation_is_planned(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1806")
@pytest.mark.parametrize("query, expected", ROWS)
def test_a_range_under_an_icu_collation_returns_postgresqls_rows(
    query: str, expected: list[list[object]], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's rows: the statement still compares under the collation."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert [list(r) for r in answer[1]] == expected
