"""`jsonb` columns' statistics and estimates (RP-1970).

A table with a `jsonb` column was never priced: ANALYZE did not model
its heap or its statistics, so EXPLAIN declined it. Its values sort as
`jsonb_cmp` orders them, its MCVs and histogram are ANALYZE's, its
equality and ordering estimates are `eqsel` / `scalarineqsel` over them
(`convert_to_scalar` cannot convert a jsonb, so a histogram bin counts
half), and its containment, key and path operators are `matchingsel`'s.
Every answer here is a private PostgreSQL 15.20 cluster's (2026-12-24).
An index over a jsonb column is not modelled (a GIN index's `jsonb_ops`
scans, and the scope decision that jsonb equality uses no B-tree), so
the tables carry none.
"""

from __future__ import annotations

import hashlib
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1970_jsonb"

_SETUP = [
    "create table jx (a int, j jsonb)",
    "insert into jx select g, (case g % 7 when 0 then null when 1 then '[]'"
    " when 2 then '{\"a\": ' || (g % 13) || '}' when 3 then (g % 5)::text"
    " when 4 then '\"s' || (g % 11) || '\"' when 5 then '[1, \"x\", ' || g || ']'"
    ' else \'{"k": {"n": [1.50, true]}, "long": "\' || repeat(\'x\', g % 200)'
    " || '\"}' end)::jsonb from generate_series(1, 2000) g",
    "analyze jx",
    "create table jy (a int, j jsonb)",
    "insert into jy select g, ('{\"n\": ' || g || '}')::jsonb from generate_series(1, 5000) g",
    "analyze jy",
]


@pytest.fixture(scope="module")
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    dsn = _dsn(rust_pg)
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")
        admin.execute(f"create database {_DB}")
    with psycopg.connect(f"{dsn} dbname={_DB}", autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
        yield c
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")


@pytest.mark.backlog_fixed("RP-1970")
def test_analyze_gathers_a_jsonb_columns_statistics(conn: psycopg.Connection) -> None:
    """ANALYZE's `pg_stats` row for a jsonb column: its MCVs and histogram
    in `jsonb_cmp` order, its average width and correlation."""
    answer = pg_answer(
        conn,
        "select null_frac::text, avg_width, n_distinct::text, most_common_vals::text,"
        " most_common_freqs::text, histogram_bounds::text, correlation::text"
        " from pg_stats where tablename = 'jx' and attname = 'j'",
    )
    assert answer[0] == "ok", answer
    row = list(answer[1][0])
    assert row[:3] == ["0.1425", 43, "-0.258"]
    assert row[6] == "0.07051538"
    # The MCVs, their frequencies and the histogram, by digest: the
    # histogram's text is 10 KB.
    assert [hashlib.sha256(t.encode()).hexdigest() for t in row[3:6]] == [
        "be95b08f4f98c9fdd983f3e5b1a89887f314055a02b52575b3ee2619f317f933",
        "bb3dc39f21f6223f6373b8212375d9a567d4eecbbeeab186f65b3c766009d003",
        "5dd87e74e3807736d8a1688d8bbb0c823f29fc6c56fa77c2984a4a84d6765828",
    ]


@pytest.mark.backlog_fixed("RP-1970")
@pytest.mark.parametrize(
    "query, expected",
    [
        (
            "select * from jx",
            [
                "Seq Scan on jx  (cost=0.00..39.00 rows=2000 width=47)",
            ],
        ),
        (
            "select * from jx where j = '[]'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=286 width=47)",
                "  Filter: (j = '[]'::jsonb)",
            ],
        ),
        (
            "select * from jx where j > '{\"a\": 3}'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=482 width=47)",
                "  Filter: (j > '{\"a\": 3}'::jsonb)",
            ],
        ),
        (
            "select * from jx where j < '\"s5\"'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=442 width=47)",
                "  Filter: (j < '\"s5\"'::jsonb)",
            ],
        ),
        (
            "select * from jx where j <> '[]'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=1429 width=47)",
                "  Filter: (j <> '[]'::jsonb)",
            ],
        ),
        (
            "select * from jx where '{\"a\": 3}' = j",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=22 width=47)",
                "  Filter: ('{\"a\": 3}'::jsonb = j)",
            ],
        ),
        (
            "select * from jx where j >= '{\"a\": 10}' and j < '{\"k\": 1}'",
            [
                "Seq Scan on jx  (cost=0.00..49.00 rows=66 width=47)",
                "  Filter: ((j >= '{\"a\": 10}'::jsonb) AND (j < '{\"k\": 1}'::jsonb))",
            ],
        ),
        (
            "select * from jx where j = '{\"a\":3}'::jsonb and a > 100",
            [
                "Seq Scan on jx  (cost=0.00..49.00 rows=21 width=47)",
                "  Filter: ((a > 100) AND (j = '{\"a\": 3}'::jsonb))",
            ],
        ),
        (
            "select j from jx order by j limit 5",
            [
                "Limit  (cost=72.22..72.23 rows=5 width=43)",
                "  ->  Sort  (cost=72.22..77.22 rows=2000 width=43)",
                "        Sort Key: j",
                "        ->  Seq Scan on jx  (cost=0.00..39.00 rows=2000 width=43)",
            ],
        ),
        (
            "select * from jx where j @> '{\"a\": 3}'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=22 width=47)",
                "  Filter: (j @> '{\"a\": 3}'::jsonb)",
            ],
        ),
        (
            "select * from jx where '{\"a\": 3}' <@ j",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=22 width=47)",
                "  Filter: ('{\"a\": 3}'::jsonb <@ j)",
            ],
        ),
        (
            'select * from jx where j <@ \'{"a": 3, "b": 1}\'',
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=22 width=47)",
                '  Filter: (j <@ \'{"a": 3, "b": 1}\'::jsonb)',
            ],
        ),
        (
            "select * from jx where j ? 'k'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=284 width=47)",
                "  Filter: (j ? 'k'::text)",
            ],
        ),
        (
            "select * from jx where j ?| array['a', 'k']",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=570 width=47)",
                "  Filter: (j ?| '{a,k}'::text[])",
            ],
        ),
        (
            "select * from jx where j ?& '{a,k}'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=1 width=47)",
                "  Filter: (j ?& '{a,k}'::text[])",
            ],
        ),
        (
            "select * from jx where j @? '$.a ? (@ > 5)'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=154 width=47)",
                "  Filter: (j @? '$.\"a\"?(@ > 5)'::jsonpath)",
            ],
        ),
        (
            "select * from jx where j @@ '$.a > 5'",
            [
                "Seq Scan on jx  (cost=0.00..44.00 rows=154 width=47)",
                "  Filter: (j @@ '($.\"a\" > 5)'::jsonpath)",
            ],
        ),
        (
            "select * from jx where j @> '{\"a\": 3}' or j = '[]'",
            [
                "Seq Scan on jx  (cost=0.00..49.00 rows=305 width=47)",
                "  Filter: ((j @> '{\"a\": 3}'::jsonb) OR (j = '[]'::jsonb))",
            ],
        ),
        (
            "select * from jx where j #>> '{k,n}' = '1'",
            [
                "Seq Scan on jx  (cost=0.00..49.00 rows=10 width=47)",
                "  Filter: ((j #>> '{k,n}'::text[]) = '1'::text)",
            ],
        ),
        (
            "select * from jx where j -> 'a' = '3'",
            [
                "Seq Scan on jx  (cost=0.00..49.00 rows=10 width=47)",
                "  Filter: ((j -> 'a'::text) = '3'::jsonb)",
            ],
        ),
        (
            "select * from jy where j = '{\"n\": 7}'",
            [
                "Seq Scan on jy  (cost=0.00..99.50 rows=1 width=29)",
                "  Filter: (j = '{\"n\": 7}'::jsonb)",
            ],
        ),
        (
            "select * from jy where j > '{\"n\": 4000}'",
            [
                "Seq Scan on jy  (cost=0.00..99.50 rows=975 width=29)",
                "  Filter: (j > '{\"n\": 4000}'::jsonb)",
            ],
        ),
    ],
)
def test_explain_prices_a_jsonb_scan(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    plan = pg_answer(conn, f"explain {query}")
    assert plan[0] == "ok", plan
    assert [r[0] for r in plan[1]] == expected


@pytest.mark.backlog_fixed("RP-1970")
@pytest.mark.parametrize(
    "query, count",
    [
        ("select count(*) from jx where j ?| array['a', 'k']", 571),
        ("select count(*) from jx where j ?& array['a']", 286),
        ("select count(*) from jx where j ?| array['zz']", 0),
        ("select count(*) from jx where j @? '$.a ? (@ > 5)'", 154),
        ("select count(*) from jx where j @@ '$.a > 5'", 154),
        ("select count(*) from jx where j >= '{\"a\": 10}' and j < '{\"k\": 1}'", 66),
    ],
)
def test_a_jsonb_operator_counts_its_rows(query: str, count: int, conn: psycopg.Connection) -> None:
    """`?|` and `?&` take a text array (`ARRAY['a', 'k']` was refused,
    "operator does not exist: jsonb ?| text[]")."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert answer[1][0][0] == count
