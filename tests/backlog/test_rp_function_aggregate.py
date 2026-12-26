"""An aggregate over a FROM function reads its Function Scan, priced, and a
bigint series answers in bigint (RP-2144).

An aggregate over `unnest`, a GROUP BY over `generate_series`, and an
aggregate over a series whose WHERE the series does not take were each
drawn at zeros, the latter two through the executor's FROM subqueries.
PostgreSQL's Aggregate reads the Function Scan itself: a plain one is
`cost_agg`'s AGG_PLAIN over the scan, which returns a column only where an
aggregate reads it; a grouped one hashes or sorts as `add_paths_to_grouping_rel`
weighs them, its groups `estimate_num_groups`' with no statistics, its scan
computing an expression key. The series' column was typed `int4` and its
values emitted as `integer` whatever the overload, so a bigint series past
the `int4` range wrapped (`3000000000` read `-1294967296`) and `sum` of one
was typed as an `integer`'s.

Every plan and answer was measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster (`--locale=C.UTF-8`, 2026-12-25).
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

PLANS = [
    (
        "select count(*) from unnest(array[1,2])",
        [
            "Aggregate  (cost=0.03..0.04 rows=1 width=8)",
            "  ->  Function Scan on unnest  (cost=0.00..0.02 rows=2 width=0)",
        ],
    ),
    (
        "select count(*) from unnest(array[1,2]) u where u > 1",
        [
            "Aggregate  (cost=0.03..0.04 rows=1 width=8)",
            "  ->  Function Scan on unnest u  (cost=0.00..0.03 rows=1 width=0)",
            "        Filter: (u > 1)",
        ],
    ),
    (
        "select count(*), max(u) from unnest(array[3,1,2]) u",
        [
            "Aggregate  (cost=0.05..0.06 rows=1 width=12)",
            "  ->  Function Scan on unnest u  (cost=0.00..0.03 rows=3 width=4)",
        ],
    ),
    (
        "select g, count(*) from generate_series(1,3) g group by g",
        [
            "HashAggregate  (cost=0.05..0.08 rows=3 width=12)",
            "  Group Key: g",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.03 rows=3 width=4)",
        ],
    ),
    (
        "select g % 2, count(*) from generate_series(1,10) g group by 1",
        [
            "HashAggregate  (cost=0.18..0.30 rows=10 width=12)",
            "  Group Key: (g % 2)",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.13 rows=10 width=4)",
        ],
    ),
    (
        "select g, count(*) from generate_series(1,3) g group by g order by g",
        [
            "GroupAggregate  (cost=0.06..0.11 rows=3 width=12)",
            "  Group Key: g",
            "  ->  Sort  (cost=0.06..0.06 rows=3 width=4)",
            "        Sort Key: g",
            "        ->  Function Scan on generate_series g  (cost=0.00..0.03 rows=3 width=4)",
        ],
    ),
    (
        "select g, count(*) from generate_series(1,3) g group by g order by g desc",
        [
            "GroupAggregate  (cost=0.06..0.11 rows=3 width=12)",
            "  Group Key: g",
            "  ->  Sort  (cost=0.06..0.06 rows=3 width=4)",
            "        Sort Key: g DESC",
            "        ->  Function Scan on generate_series g  (cost=0.00..0.03 rows=3 width=4)",
        ],
    ),
    (
        "select g, sum(g) from generate_series(1,3) g where g > 1 group by g",
        [
            "HashAggregate  (cost=0.05..0.06 rows=1 width=12)",
            "  Group Key: g",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.04 rows=1 width=4)",
            "        Filter: (g > 1)",
        ],
    ),
    (
        "select g, count(*) from generate_series(1,1000) g group by g",
        [
            "HashAggregate  (cost=15.00..17.00 rows=200 width=12)",
            "  Group Key: g",
            "  ->  Function Scan on generate_series g  (cost=0.00..10.00 rows=1000 width=4)",
        ],
    ),
    (
        "select g, count(*) from generate_series(1,1000) g where g < 100 group by g",
        [
            "HashAggregate  (cost=14.17..15.91 rows=174 width=12)",
            "  Group Key: g",
            "  ->  Function Scan on generate_series g  (cost=0.00..12.50 rows=333 width=4)",
            "        Filter: (g < 100)",
        ],
    ),
    (
        "select count(*) from generate_series(1,1000) g group by g % 7",
        [
            "HashAggregate  (cost=17.50..20.00 rows=200 width=12)",
            "  Group Key: (g % 7)",
            "  ->  Function Scan on generate_series g  (cost=0.00..12.50 rows=1000 width=4)",
        ],
    ),
    (
        "select g, count(*) from generate_series(1::bigint,5) g group by g",
        [
            "HashAggregate  (cost=0.08..0.13 rows=5 width=16)",
            "  Group Key: g",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.05 rows=5 width=8)",
        ],
    ),
    (
        "select count(*) from generate_series(1,10) g where g % 2 = 0",
        [
            "Aggregate  (cost=0.15..0.17 rows=1 width=8)",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.15 rows=1 width=0)",
            "        Filter: ((g % 2) = 0)",
        ],
    ),
    (
        "select count(*) from generate_series(1,10) g where g::text = '3'",
        [
            "Aggregate  (cost=0.18..0.19 rows=1 width=8)",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.18 rows=1 width=0)",
            "        Filter: ((g)::text = '3'::text)",
        ],
    ),
    (
        "(verbose) select g, count(*) from generate_series(1,3) g group by g",
        [
            "HashAggregate  (cost=0.05..0.08 rows=3 width=12)",
            "  Output: g, count(*)",
            "  Group Key: g.g",
            "  ->  Function Scan on pg_catalog.generate_series g  (cost=0.00..0.03 rows=3 width=4)",
            "        Output: g",
            "        Function Call: generate_series(1, 3)",
        ],
    ),
    (
        "(verbose) select count(*) from unnest(array[1,2]) u",
        [
            "Aggregate  (cost=0.03..0.04 rows=1 width=8)",
            "  Output: count(*)",
            "  ->  Function Scan on pg_catalog.unnest u  (cost=0.00..0.02 rows=2 width=0)",
            "        Output: u",
            "        Function Call: unnest('{1,2}'::integer[])",
        ],
    ),
    (
        "(costs off) select g, count(*) from generate_series(1,3) g group by g",
        ["HashAggregate", "  Group Key: g", "  ->  Function Scan on generate_series g"],
    ),
    (
        "select g % 3, count(*) from generate_series(1,30) g where g % 2 = 0 group by 1",
        [
            "HashAggregate  (cost=0.46..0.47 rows=1 width=12)",
            "  Group Key: (g % 3)",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.45 rows=1 width=4)",
            "        Filter: ((g % 2) = 0)",
        ],
    ),
    (
        "select g, max(g) from generate_series(1,300) g group by g order by g",
        [
            "Sort  (cost=14.15..14.65 rows=200 width=8)",
            "  Sort Key: g",
            "  ->  HashAggregate  (cost=4.50..6.50 rows=200 width=8)",
            "        Group Key: g",
            "        ->  Function Scan on generate_series g  (cost=0.00..3.00 rows=300 width=4)",
        ],
    ),
    (
        "select count(*) from generate_series(1,10) g where g % 3 = 1 and g > 2",
        [
            "Aggregate  (cost=0.18..0.19 rows=1 width=8)",
            "  ->  Function Scan on generate_series g  (cost=0.00..0.18 rows=1 width=0)",
            "        Filter: ((g > 2) AND ((g % 3) = 1))",
        ],
    ),
    (
        "select g, count(*) from generate_series(1,6) g group by g order by g desc",
        [
            "GroupAggregate  (cost=0.14..0.25 rows=6 width=12)",
            "  Group Key: g",
            "  ->  Sort  (cost=0.14..0.16 rows=6 width=4)",
            "        Sort Key: g DESC",
            "        ->  Function Scan on generate_series g  (cost=0.00..0.06 rows=6 width=4)",
        ],
    ),
]

ANSWERS = [
    (
        "select pg_typeof(sum(g)), pg_typeof(max(g)), pg_typeof(min(g)), pg_typeof(avg(g)), "
        "sum(g), max(g), avg(g) from generate_series(1::bigint, 4) g",
        [["numeric", "bigint", "bigint", "numeric", "10", "4", "2.5000000000000000"]],
    ),
    (
        "select pg_typeof(sum(g)), sum(g), count(*) from generate_series(3000000000::bigint, "
        "3000000001) g",
        [["numeric", "6000000001", "2"]],
    ),
    (
        "select g, count(*) from generate_series(3000000000::bigint, 3000000002) g group by "
        "g order by g",
        [["3000000000", "1"], ["3000000001", "1"], ["3000000002", "1"]],
    ),
    (
        "select g from generate_series(3000000000::bigint, 3000000001) g",
        [["3000000000"], ["3000000001"]],
    ),
    (
        "select pg_typeof(g), pg_typeof(g + 1), g * 2 from generate_series(1::bigint, 2) g",
        [["bigint", "bigint", "2"], ["bigint", "bigint", "4"]],
    ),
    ("select generate_series(3000000000::bigint, 3000000001)", [["3000000000"], ["3000000001"]]),
    (
        "select pg_typeof(generate_series) from generate_series(3000000000, 3000000000)",
        [["bigint"]],
    ),
    (
        "select g from generate_series(3000000000::bigint, 3000000004, 2) g where g > 3000000001",
        [["3000000002"], ["3000000004"]],
    ),
    (
        "select count(*) from generate_series(3000000000::bigint, 3000000004) g where g % 2 = 0",
        [["3"]],
    ),
    (
        "select sum(x), pg_typeof(sum(x)) from (select g from generate_series(1::bigint, 3) "
        "g) s(x)",
        [["6", "numeric"]],
    ),
]


def _connect(server: object) -> psycopg.Connection:
    return psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True)


@pytest.mark.backlog_fixed("RP-2144")
@pytest.mark.parametrize("query, expected", PLANS)
def test_an_aggregate_over_a_function_is_priced(
    query: str, expected: list[str], rust_pg: object
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    with _connect(rust_pg) as c:
        plan = [r[0] for r in c.execute(f"explain {query}").fetchall()]
    assert plan == expected


@pytest.mark.backlog_fixed("RP-2144")
@pytest.mark.parametrize("query, expected", ANSWERS)
def test_a_bigint_series_answers_in_bigint(
    query: str, expected: list[list[str]], rust_pg: object
) -> None:
    """PostgreSQL 15.20's rows, each value as text."""
    with _connect(rust_pg) as c:
        rows = [list(map(str, r)) for r in c.execute(query).fetchall()]
    assert rows == expected
