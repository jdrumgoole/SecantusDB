"""A FROM function's sort by a column its WHERE fixes is redundant, and a
function's own column name resolves under an alias (RP-2139).

`select * from generate_series(1,3) g where g = 2 order by g` drew a `Sort`
over the Function Scan, as did `g = (select 2)`, `unnest`, and the other
built-in set-returning functions. PostgreSQL puts the constant, or the
InitPlan's output Param, in the column's equivalence class
(`ec_has_const`), so the pathkey is redundant (`pathkey_is_redundant`) and
the scan is read in no order, under a DISTINCT's Unique and a WITH TIES
Limit too. A constant outside the column's btree operator family
(`g = 2.5`, a `numeric`) joins no class and sorts still.

A function that names its one column (`jsonb_array_elements_text`'s
`value`) was refused 42703 when the statement had a WHERE and the column
was read by that name: parse analysis named the column after the alias,
where `chooseScalarFunctionAlias` keeps the function's own.

Every plan and answer was measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster (`--locale=C.UTF-8`, 2026-12-25).
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

PLANS = [
    (
        "explain select * from generate_series(1,3) g where g = 2 order by g desc",
        [
            "Function Scan on generate_series g  (cost=0.00..0.04 rows=1 width=4)",
            "  Filter: (g = 2)",
        ],
    ),
    (
        "explain select * from generate_series(1,3) g where g = (select 2) order by g desc",
        [
            "Function Scan on generate_series g  (cost=0.01..0.05 rows=1 width=4)",
            "  Filter: (g = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    (
        "explain select * from generate_series(1,3) g where g = 2 order by g",
        [
            "Function Scan on generate_series g  (cost=0.00..0.04 rows=1 width=4)",
            "  Filter: (g = 2)",
        ],
    ),
    (
        "explain select * from unnest(array[1,2]) u where u = 2 order by u",
        ["Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=4)", "  Filter: (u = 2)"],
    ),
    (
        "explain (costs off) select * from generate_series(1,3) g where g > 2 order by g",
        [
            "Sort",
            "  Sort Key: g",
            "  ->  Function Scan on generate_series g",
            "        Filter: (g > 2)",
        ],
    ),
    (
        "explain (costs off) select g from generate_series(1,3) g where g = 2 order by g limit 1",
        ["Limit", "  ->  Function Scan on generate_series g", "        Filter: (g = 2)"],
    ),
    (
        "explain (costs off) select * from generate_series(1,3) g where g = 2.5 order by g",
        [
            "Sort",
            "  Sort Key: g",
            "  ->  Function Scan on generate_series g",
            "        Filter: ((g)::numeric = 2.5)",
        ],
    ),
    (
        "explain (costs off) select * from generate_series(1,3) g where g = (select 2.5) "
        "order by g",
        [
            "Sort",
            "  Sort Key: g.g",
            "  InitPlan 1 (returns $0)",
            "    ->  Result",
            "  ->  Function Scan on generate_series g",
            "        Filter: ((g)::numeric = $0)",
        ],
    ),
    (
        "explain select * from generate_series(1,3) g where g = (select 2::int8) order by g",
        [
            "Function Scan on generate_series g  (cost=0.01..0.05 rows=1 width=4)",
            "  Filter: (g = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=8)",
        ],
    ),
    (
        "explain (costs off) select distinct g from generate_series(1,3) g where g = 2 order by g",
        ["Unique", "  ->  Function Scan on generate_series g", "        Filter: (g = 2)"],
    ),
    (
        "explain (costs off) select * from generate_series(1,3) g where g = 2 order by g "
        "fetch first 1 rows with ties",
        ["Limit", "  ->  Function Scan on generate_series g", "        Filter: (g = 2)"],
    ),
    (
        "explain select * from generate_series(1::bigint,3) g where g = 2 order by g",
        [
            "Function Scan on generate_series g  (cost=0.00..0.04 rows=1 width=8)",
            "  Filter: (g = 2)",
        ],
    ),
    (
        "explain (costs off) select * from generate_series(1,3) g where g = 2 or g = 3 order by g",
        [
            "Sort",
            "  Sort Key: g",
            "  ->  Function Scan on generate_series g",
            "        Filter: ((g = 2) OR (g = 3))",
        ],
    ),
    (
        "explain (costs off) select * from generate_series(1,3) g where g + 0 = 2 order by g",
        [
            "Sort",
            "  Sort Key: g",
            "  ->  Function Scan on generate_series g",
            "        Filter: ((g + 0) = 2)",
        ],
    ),
    (
        "explain select * from generate_series(1,3) g where g = '2' order by g",
        [
            "Function Scan on generate_series g  (cost=0.00..0.04 rows=1 width=4)",
            "  Filter: (g = 2)",
        ],
    ),
    (
        "explain select * from generate_series(1,3) g where 2 = g and g > 0 order by g desc",
        [
            "Function Scan on generate_series g  (cost=0.00..0.05 rows=1 width=4)",
            "  Filter: ((g > 0) AND (2 = g))",
        ],
    ),
    (
        "explain select * from unnest(array[1,2]) u where u = (select 2) order by u",
        [
            "Function Scan on unnest u  (cost=0.01..0.04 rows=1 width=4)",
            "  Filter: (u = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    (
        "explain (costs off) select * from unnest(array[1,2]) u where u = 2.5 order by u",
        [
            "Sort",
            "  Sort Key: u",
            "  ->  Function Scan on unnest u",
            "        Filter: ((u)::numeric = 2.5)",
        ],
    ),
    (
        "explain (costs off) select * from unnest(array[1,2]) u where u > 1 order by u",
        ["Sort", "  Sort Key: u", "  ->  Function Scan on unnest u", "        Filter: (u > 1)"],
    ),
    (
        "explain select * from jsonb_array_elements_text('[1,2]') e where e = '1' order by e",
        [
            "Function Scan on jsonb_array_elements_text e  (cost=0.00..1.25 rows=1 width=32)",
            "  Filter: (value = '1'::text)",
        ],
    ),
    (
        "explain select * from jsonb_array_elements_text('[1,2]') e where value = '1' order "
        "by value",
        [
            "Function Scan on jsonb_array_elements_text e  (cost=0.00..1.25 rows=1 width=32)",
            "  Filter: (value = '1'::text)",
        ],
    ),
    (
        "explain select * from generate_subscripts(array[1,2],1) s where s = 1 order by s",
        [
            "Function Scan on generate_subscripts s  (cost=0.00..12.50 rows=5 width=4)",
            "  Filter: (s = 1)",
        ],
    ),
    (
        "explain (costs off) select u from unnest(array[1,2]) u where u = 2 order by u limit 1",
        ["Limit", "  ->  Function Scan on unnest u", "        Filter: (u = 2)"],
    ),
    (
        "explain (costs off) select distinct u from unnest(array[1,2]) u where u = 2 order by u",
        ["Unique", "  ->  Function Scan on unnest u", "        Filter: (u = 2)"],
    ),
    (
        "explain (costs off) select * from unnest(array[1,2]) u where u = 2 order by u fetch "
        "first 1 rows with ties",
        ["Limit", "  ->  Function Scan on unnest u", "        Filter: (u = 2)"],
    ),
    (
        "explain select * from unnest(array['b','a']) u where u = 'a' order by u",
        [
            "Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=32)",
            "  Filter: (u = 'a'::text)",
        ],
    ),
]

ANSWERS = [
    ("select * from generate_series(1,3) g where g = 2 order by g desc", [["2"]]),
    ("select * from generate_series(1,3) g where g = (select 2) order by g desc", [["2"]]),
    ("select * from unnest(array[1,2,2]) u where u = 2 order by u", [["2"], ["2"]]),
    ("select distinct u from unnest(array[1,2,2]) u where u = 2 order by u", [["2"]]),
    (
        "select * from unnest(array[1,2,2,3]) u where u = 2 order by u fetch first 1 rows "
        "with ties",
        [["2"], ["2"]],
    ),
    ("select * from generate_series(1,5) g where g = (select 4) order by g limit 1", [["4"]]),
    ("select value from jsonb_array_elements_text('[1,2,1]') e where value = '1'", [["1"], ["1"]]),
    ("select value from jsonb_array_elements_text('[1,2,1]') where value = '1'", [["1"], ["1"]]),
    (
        "select value from jsonb_array_elements_text('[1,2,1]') e where e = '1' order by e",
        [["1"], ["1"]],
    ),
    ("select e from jsonb_array_elements_text('[1,2,1]') e where e = '1'", [["1"], ["1"]]),
    (
        "select value, e from jsonb_array_elements_text('[1,2]') e where true",
        [["1", "1"], ["2", "2"]],
    ),
    (
        "select value from jsonb_array_elements('[1,2,1]') e where value = '1'::jsonb",
        [["1"], ["1"]],
    ),
    ("select x from unnest(array[1,2]) x where x = 1", [["1"]]),
    (
        "select * from jsonb_array_elements_text('[1,2,1]') e where value = '1' order by value",
        [["1"], ["1"]],
    ),
    (
        "select pg_typeof(value) from json_array_elements_text('[\"a\"]') j where value = 'a'",
        [["text"]],
    ),
]


def _connect(server: object) -> psycopg.Connection:
    return psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True)


@pytest.mark.backlog_fixed("RP-2139")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_fixed_function_column_sorts_nothing(
    query: str, expected: list[str], rust_pg: object
) -> None:
    """PostgreSQL 15.20's plan."""
    with _connect(rust_pg) as c:
        plan = [r[0] for r in c.execute(query).fetchall()]
    assert plan == expected


@pytest.mark.backlog_fixed("RP-2139")
@pytest.mark.parametrize("query, expected", ANSWERS)
def test_a_fixed_function_column_answers_as_postgres(
    query: str, expected: list[list[str]], rust_pg: object
) -> None:
    """PostgreSQL 15.20's rows, each value as text."""
    with _connect(rust_pg) as c:
        rows = [list(map(str, r)) for r in c.execute(query).fetchall()]
    assert rows == expected
