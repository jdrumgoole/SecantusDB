"""A built-in FROM function's scan is priced, its Filter drawn (RP-2137).

A built-in set-returning function answered at plan time -- `unnest` of a
constant array, `jsonb_array_elements`, `json_each`, `regexp_split_to_table`
-- is planned as its rows' VALUES list and drawn as the Function Scan it
stands for, but only a user function's was priced: the scan was `(cost=0.00..
0.00 rows=0 width=0)` and lost its Filter. It is now `cost_functionscan`'s:
the function's `procost` at startup, `cpu_tuple_cost` a row over its support
function's rows (an array's length) or its `prorows`, its result columns'
widths (`pg_proc`'s OUT columns, a polymorphic one resolved from its
argument), and the Filter's operators a row over that, its selectivity with
no statistics. The Filter's pricing, shared with a series' and a CTE Scan's,
now charges a cast (`cost_qual_eval` of its FuncExpr or CoerceViaIO), an
integer column compared with a float constant (`int4_numeric`), and BETWEEN.

Every plan was measured on a private, freshly initdb'd PostgreSQL 15.20
cluster (`--locale=C.UTF-8`, 2026-12-25).
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

PLANS = [
    (
        "select * from unnest(array[1,2]) u",
        ["Function Scan on unnest u  (cost=0.00..0.02 rows=2 width=4)"],
    ),
    (
        "select * from unnest(array[1,2]) u where u = 2",
        ["Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=4)", "  Filter: (u = 2)"],
    ),
    (
        "(costs off) select * from unnest(array[1,2]) u where u = 2",
        ["Function Scan on unnest u", "  Filter: (u = 2)"],
    ),
    (
        "select * from jsonb_array_elements('[1,2]') j where j::text = '1'",
        [
            "Function Scan on jsonb_array_elements j  (cost=0.00..1.75 rows=1 width=32)",
            "  Filter: ((value)::text = '1'::text)",
        ],
    ),
    (
        "select * from jsonb_array_elements('[1,2]') j",
        ["Function Scan on jsonb_array_elements j  (cost=0.00..1.00 rows=100 width=32)"],
    ),
    (
        "select * from generate_series(1, 10) g",
        ["Function Scan on generate_series g  (cost=0.00..0.10 rows=10 width=4)"],
    ),
    (
        "select * from generate_series(1, 10) g where g > 3",
        [
            "Function Scan on generate_series g  (cost=0.00..0.13 rows=3 width=4)",
            "  Filter: (g > 3)",
        ],
    ),
    (
        "select * from generate_series(1, 1000000) g where g < 5",
        [
            "Function Scan on generate_series g  (cost=0.00..12500.00 rows=333333 width=4)",
            "  Filter: (g < 5)",
        ],
    ),
    (
        "select * from regexp_split_to_table('a b c', ' ') s",
        ["Function Scan on regexp_split_to_table s  (cost=0.00..10.00 rows=1000 width=32)"],
    ),
    (
        "select * from json_each('{\"a\":1}') e where e.key = 'a'",
        [
            "Function Scan on json_each e  (cost=0.00..1.25 rows=1 width=64)",
            "  Filter: (key = 'a'::text)",
        ],
    ),
    (
        "select * from unnest('{1,2,3}'::int[]) u where u > 1",
        ["Function Scan on unnest u  (cost=0.00..0.04 rows=1 width=4)", "  Filter: (u > 1)"],
    ),
    (
        "select * from unnest(array['a','b']) t(v) where v = 'a'",
        [
            "Function Scan on unnest t  (cost=0.00..0.03 rows=1 width=32)",
            "  Filter: (v = 'a'::text)",
        ],
    ),
    (
        "select * from unnest(array['a','b']) t(v) where v = 'a' or v = 'b'",
        [
            "Function Scan on unnest t  (cost=0.00..0.03 rows=2 width=32)",
            "  Filter: ((v = 'a'::text) OR (v = 'b'::text))",
        ],
    ),
    (
        "select * from regexp_split_to_table('a b c', ' ') s where s <> 'b'",
        [
            "Function Scan on regexp_split_to_table s  (cost=0.00..12.50 rows=995 width=32)",
            "  Filter: (s <> 'b'::text)",
        ],
    ),
    (
        "select * from jsonb_each('{\"a\":1}') e where e.key = 'a' and e.value::text = '1'",
        [
            "Function Scan on jsonb_each e  (cost=0.00..2.00 rows=1 width=64)",
            "  Filter: ((key = 'a'::text) AND ((value)::text = '1'::text))",
        ],
    ),
    (
        "select * from jsonb_array_elements_text('[\"a\",\"b\"]') x where x = 'a'",
        [
            "Function Scan on jsonb_array_elements_text x  (cost=0.00..1.25 rows=1 width=32)",
            "  Filter: (value = 'a'::text)",
        ],
    ),
    (
        "select * from json_array_elements('[1,2]') j where j::text = '1'",
        [
            "Function Scan on json_array_elements j  (cost=0.00..1.75 rows=1 width=32)",
            "  Filter: ((value)::text = '1'::text)",
        ],
    ),
    (
        "select * from unnest(array[1.5, 2.5]) n where n > 2",
        [
            "Function Scan on unnest n  (cost=0.00..0.03 rows=1 width=32)",
            "  Filter: (n > '2'::numeric)",
        ],
    ),
    (
        "select * from unnest(array[1,2]) u where u = 2.0",
        [
            "Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=4)",
            "  Filter: ((u)::numeric = 2.0)",
        ],
    ),
    (
        "select * from jsonb_object_keys('{\"a\":1,\"b\":2}') k where k = 'a'",
        [
            "Function Scan on jsonb_object_keys k  (cost=0.00..1.25 rows=1 width=32)",
            "  Filter: (k = 'a'::text)",
        ],
    ),
    (
        "select * from string_to_table('a,b', ',') s where s = 'a'",
        [
            "Function Scan on string_to_table s  (cost=0.00..12.50 rows=5 width=32)",
            "  Filter: (s = 'a'::text)",
        ],
    ),
    (
        "select * from unnest(array[1,2]) u where u + 1 = 3",
        ["Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=4)", "  Filter: ((u + 1) = 3)"],
    ),
    (
        "select * from unnest(array[1,2]) u where u::text = '1'",
        [
            "Function Scan on unnest u  (cost=0.00..0.04 rows=1 width=4)",
            "  Filter: ((u)::text = '1'::text)",
        ],
    ),
    (
        "select * from unnest(array[1,2]) u where u between 1 and 2",
        [
            "Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=4)",
            "  Filter: ((u >= 1) AND (u <= 2))",
        ],
    ),
    (
        "select * from json_each_text('{\"a\":\"x\"}') e where value = 'x'",
        [
            "Function Scan on json_each_text e  (cost=0.00..1.25 rows=1 width=64)",
            "  Filter: (value = 'x'::text)",
        ],
    ),
    (
        "select * from unnest(null::int[]) u",
        ["Function Scan on unnest u  (cost=0.00..0.01 rows=1 width=4)"],
    ),
    (
        "select * from unnest('{}'::int[]) u",
        ["Function Scan on unnest u  (cost=0.00..0.01 rows=1 width=4)"],
    ),
    (
        "select * from unnest(array[1,2]) u where u not between 1 and 2",
        [
            "Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=4)",
            "  Filter: ((u < 1) OR (u > 2))",
        ],
    ),
    (
        "select * from unnest(array[1,2]) u where u < 2.0",
        [
            "Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=4)",
            "  Filter: ((u)::numeric < 2.0)",
        ],
    ),
    (
        "select * from generate_series(1, 10) g where g < 2.5",
        [
            "Function Scan on generate_series g  (cost=0.00..0.15 rows=3 width=4)",
            "  Filter: ((g)::numeric < 2.5)",
        ],
    ),
    (
        "select * from generate_series(1, 10) g where g = 2.0",
        [
            "Function Scan on generate_series g  (cost=0.00..0.15 rows=1 width=4)",
            "  Filter: ((g)::numeric = 2.0)",
        ],
    ),
    (
        "select * from generate_series(1, 10) g where g between 2 and 4",
        [
            "Function Scan on generate_series g  (cost=0.00..0.15 rows=1 width=4)",
            "  Filter: ((g >= 2) AND (g <= 4))",
        ],
    ),
    (
        "select * from generate_series(1, 10) g where g not between 2 and 4",
        [
            "Function Scan on generate_series g  (cost=0.00..0.15 rows=6 width=4)",
            "  Filter: ((g < 2) OR (g > 4))",
        ],
    ),
    (
        "with c as materialized (select g from generate_series(1, 10) g) select * from c "
        "where g < 2.5",
        [
            "CTE Scan on c  (cost=0.10..0.35 rows=3 width=4)",
            "  Filter: ((g)::numeric < 2.5)",
            "  CTE c",
            "    ->  Function Scan on generate_series g  (cost=0.00..0.10 rows=10 width=4)",
        ],
    ),
    (
        "with c as materialized (select g from generate_series(1, 10) g) select * from c "
        "where g between 2 and 4",
        [
            "CTE Scan on c  (cost=0.10..0.35 rows=1 width=4)",
            "  Filter: ((g >= 2) AND (g <= 4))",
            "  CTE c",
            "    ->  Function Scan on generate_series g  (cost=0.00..0.10 rows=10 width=4)",
        ],
    ),
]


@pytest.mark.backlog_fixed("RP-2137")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_builtin_function_scan_is_priced(
    query: str, expected: list[str], rust_pg: object
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        plan = [r[0] for r in c.execute(f"explain {query}").fetchall()]
    assert plan == expected
