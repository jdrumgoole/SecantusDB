"""EXPLAIN VERBOSE of a FROM function names its schema and prints its Output
and Function Call (RP-2064).

`explain (verbose) select 1 from generate_series(1,2)` printed `Function
Scan on generate_series` with nothing under it; PostgreSQL names the
function's relation by its schema (`pg_catalog.generate_series`, a user
function's `public.f`) and, as `ExplainNode` does for a FunctionScan, prints
its target list and then its `Function Call` (`show_expression` of the
call), a qual prefixed by the relation's name. The relation is the
function's result (`addRangeTableEntryForFunction`): its OUT columns, or one
column of its SETOF type named by the alias, else the function. An
aggregate over a series reads the Function Scan itself under VERBOSE too
(RP-2144's drawing), its scan printing the same.

Every plan was measured on a private, freshly initdb'd PostgreSQL 15.20
cluster (`--locale=C.UTF-8`, 2026-12-25).
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

PLANS = [
    (
        "(verbose, costs off) select 1 from generate_series(1,2)",
        [
            "Function Scan on pg_catalog.generate_series",
            "  Output: 1",
            "  Function Call: generate_series(1, 2)",
        ],
    ),
    (
        "(verbose, costs off) select * from generate_series(1,2) g",
        [
            "Function Scan on pg_catalog.generate_series g",
            "  Output: g",
            "  Function Call: generate_series(1, 2)",
        ],
    ),
    (
        "(verbose, costs off) select g + 1 from generate_series(1,2) g where g > 1",
        [
            "Function Scan on pg_catalog.generate_series g",
            "  Output: (g + 1)",
            "  Function Call: generate_series(1, 2)",
            "  Filter: (g.g > 1)",
        ],
    ),
    (
        "(verbose, costs off) select * from unnest(array[1,2]) u where u = 2",
        [
            "Function Scan on pg_catalog.unnest u",
            "  Output: u",
            "  Function Call: unnest('{1,2}'::integer[])",
            "  Filter: (u.u = 2)",
        ],
    ),
    (
        "(verbose, costs off) select value from jsonb_array_elements('[1,2]') j",
        [
            "Function Scan on pg_catalog.jsonb_array_elements j",
            "  Output: value",
            "  Function Call: jsonb_array_elements('[1, 2]'::jsonb)",
        ],
    ),
    (
        "(verbose, costs off) select * from json_each('{\"a\":1}') e",
        [
            "Function Scan on pg_catalog.json_each e",
            "  Output: key, value",
            "  Function Call: json_each('{\"a\":1}'::json)",
        ],
    ),
    (
        "(verbose, costs off) select * from regexp_split_to_table('a b', ' ') s",
        [
            "Function Scan on pg_catalog.regexp_split_to_table s",
            "  Output: s",
            "  Function Call: regexp_split_to_table('a b'::text, ' '::text)",
        ],
    ),
    (
        "(verbose) select * from generate_series(1,2) g",
        [
            "Function Scan on pg_catalog.generate_series g  (cost=0.00..0.02 rows=2 width=4)",
            "  Output: g",
            "  Function Call: generate_series(1, 2)",
        ],
    ),
    (
        "(verbose, costs off) select * from generate_series(1,2) g order by g desc",
        [
            "Sort",
            "  Output: g",
            "  Sort Key: g.g DESC",
            "  ->  Function Scan on pg_catalog.generate_series g",
            "        Output: g",
            "        Function Call: generate_series(1, 2)",
        ],
    ),
    (
        "(verbose, costs off) select * from generate_series(1,2) as g(x)",
        [
            "Function Scan on pg_catalog.generate_series g",
            "  Output: x",
            "  Function Call: generate_series(1, 2)",
        ],
    ),
    (
        "(verbose, costs off) select x from generate_series(1,2) as g(x) where x > 1",
        [
            "Function Scan on pg_catalog.generate_series g",
            "  Output: x",
            "  Function Call: generate_series(1, 2)",
            "  Filter: (g.x > 1)",
        ],
    ),
    (
        "(verbose, costs off) select k2, value from json_each('{\"a\":1}') as e(k2) where k2 = 'a'",
        [
            "Function Scan on pg_catalog.json_each e",
            "  Output: k2, value",
            "  Function Call: json_each('{\"a\":1}'::json)",
            "  Filter: (e.k2 = 'a'::text)",
        ],
    ),
    (
        "(verbose, costs off) select e.value from json_each('{\"a\":1}') e where e.key = 'a'",
        [
            "Function Scan on pg_catalog.json_each e",
            "  Output: value",
            "  Function Call: json_each('{\"a\":1}'::json)",
            "  Filter: (e.key = 'a'::text)",
        ],
    ),
    (
        "(verbose, costs off) select * from generate_series(1,5) g limit 2",
        [
            "Limit",
            "  Output: g",
            "  ->  Function Scan on pg_catalog.generate_series g",
            "        Output: g",
            "        Function Call: generate_series(1, 5)",
        ],
    ),
    (
        "(verbose, costs off) select * from unnest(array['a','b']) as u(t) where t like 'a%'",
        [
            "Function Scan on pg_catalog.unnest u",
            "  Output: t",
            "  Function Call: unnest('{a,b}'::text[])",
            "  Filter: (u.t ~~ 'a%'::text)",
        ],
    ),
    (
        "(verbose, costs off) select * from jsonb_each_text('{\"a\":\"1\"}') where value = '1'",
        [
            "Function Scan on pg_catalog.jsonb_each_text",
            "  Output: key, value",
            '  Function Call: jsonb_each_text(\'{"a": "1"}\'::jsonb)',
            "  Filter: (jsonb_each_text.value = '1'::text)",
        ],
    ),
    (
        "(verbose, costs off) select * from pg_catalog.generate_series(1,2) g",
        [
            "Function Scan on pg_catalog.generate_series g",
            "  Output: g",
            "  Function Call: generate_series(1, 2)",
        ],
    ),
    (
        "(verbose, costs off) select count(*) from generate_series(1,5) g",
        [
            "Aggregate",
            "  Output: count(*)",
            "  ->  Function Scan on pg_catalog.generate_series g",
            "        Output: g",
            "        Function Call: generate_series(1, 5)",
        ],
    ),
    (
        "(verbose, costs off) select count(*) from generate_series(1,5) g where g > 2",
        [
            "Aggregate",
            "  Output: count(*)",
            "  ->  Function Scan on pg_catalog.generate_series g",
            "        Output: g",
            "        Function Call: generate_series(1, 5)",
            "        Filter: (g.g > 2)",
        ],
    ),
    (
        "(verbose, costs off) select count(*), max(g) from generate_series(1,5) g",
        [
            "Aggregate",
            "  Output: count(*), max(g)",
            "  ->  Function Scan on pg_catalog.generate_series g",
            "        Output: g",
            "        Function Call: generate_series(1, 5)",
        ],
    ),
    (
        "(verbose, costs off) select count(*) from generate_series(1,5)",
        [
            "Aggregate",
            "  Output: count(*)",
            "  ->  Function Scan on pg_catalog.generate_series",
            "        Output: generate_series",
            "        Function Call: generate_series(1, 5)",
        ],
    ),
    (
        "(verbose) select sum(g) from generate_series(1,10) g where g < 4",
        [
            "Aggregate  (cost=0.14..0.15 rows=1 width=8)",
            "  Output: sum(g)",
            "  ->  Function Scan on pg_catalog.generate_series g  (cost=0.00..0.13 rows=3 width=4)",
            "        Output: g",
            "        Function Call: generate_series(1, 10)",
            "        Filter: (g.g < 4)",
        ],
    ),
    (
        "select count(*) from generate_series(1,5) g",
        [
            "Aggregate  (cost=0.07..0.07 rows=1 width=8)",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.05 rows=5 width=0)",
        ],
    ),
    (
        "(verbose, costs off) select count(*) from unnest(array[1,2]) u",
        [
            "Aggregate",
            "  Output: count(*)",
            "  ->  Function Scan on pg_catalog.unnest u",
            "        Output: u",
            "        Function Call: unnest('{1,2}'::integer[])",
        ],
    ),
    (
        "(verbose, costs off) select avg(x) from generate_series(1,3) as s(x)",
        [
            "Aggregate",
            "  Output: avg(x)",
            "  ->  Function Scan on pg_catalog.generate_series s",
            "        Output: x",
            "        Function Call: generate_series(1, 3)",
        ],
    ),
]

USER_PLANS = [
    (
        "(verbose, costs off) select * from f2064(3) z",
        ["Function Scan on public.f2064 z", "  Output: z", "  Function Call: f2064(3)"],
    ),
    (
        "(verbose) select * from f2064(3)",
        [
            "Function Scan on public.f2064  (cost=0.25..10.25 rows=1000 width=4)",
            "  Output: f2064",
            "  Function Call: f2064(3)",
        ],
    ),
    (
        "(verbose, costs off) select z from f2064(3) z where z > 1",
        [
            "Function Scan on public.f2064 z",
            "  Output: z",
            "  Function Call: f2064(3)",
            "  Filter: (z.z > 1)",
        ],
    ),
]

_FUNCTION = (
    "create function f2064(n int) returns setof int language sql as 'select generate_series(1, n)'"
)


def _plan(server: object, query: str) -> list[str]:
    with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
        return [r[0] for r in c.execute(f"explain {query}").fetchall()]


@pytest.mark.backlog_fixed("RP-2064")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_function_scan_prints_its_output_and_call(
    query: str, expected: list[str], rust_pg: object
) -> None:
    """PostgreSQL 15.20's plan."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2064")
def test_a_user_function_scan_names_its_schema(rust_pg: object) -> None:
    """A user function's relation is in `public`, its call unqualified."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute(_FUNCTION)
        try:
            plans = [
                (q, [r[0] for r in c.execute(f"explain {q}").fetchall()]) for q, _ in USER_PLANS
            ]
        finally:
            c.execute("drop function f2064")
    assert plans == USER_PLANS
