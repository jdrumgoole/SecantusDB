"""What working RP-303 (a cancel late in a named Parse) found: plans EXPLAIN
draws differently for statements whose rows already match PostgreSQL's.

Every answer here was measured on PostgreSQL 15.20; the statements read no
table, so none needs objects.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan


@pytest.mark.backlog_fixed("RP-2132")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain (costs off) select * from (select 1 as a, 2 as b) s", ["Result"]),
        ("explain (costs off) with c as (select 1 as a) select * from c", ["Result"]),
        (
            "explain (verbose, costs off) select * from (select 1 as a, 2 as b) s",
            ["Result", "  Output: 1, 2"],
        ),
    ],
)
def test_a_from_less_subquery_alone_is_pulled_up(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It printed `Subquery Scan` over the subquery's `Result` (RP-2132):
    such a subquery was pulled up only beside another FROM item."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2134")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select * from (select 1 as a limit 1) s",
            ["Limit", "  ->  Result"],
        ),
        ("explain (costs off) select * from (select 1 as a, 2 as b) s order by a", ["Result"]),
        (
            "explain (costs off) select * from (select generate_series(1,3) as a) s",
            ["ProjectSet", "  ->  Result"],
        ),
        ("explain (costs off) select * from (values (1,2)) s(a,b)", ["Result"]),
        ("explain (costs off) select s from (select 1 as a) s", ["Result"]),
        (
            "explain (costs off) select a, count(*) from (select 1 as a) s group by a",
            ["GroupAggregate", "  Group Key: 1", "  ->  Result"],
        ),
        ("explain (costs off) with c(x) as (select 1) select * from c", ["Result"]),
        ("explain (costs off) select * from (select 1 as a) s, (select 2 as b) t", ["Result"]),
        ("explain (costs off) select * from (select 'x' as a) s", ["Result"]),
        (
            "explain select * from (select 1 as a where false) s",
            ["Result  (cost=0.00..0.00 rows=0 width=4)", "  One-Time Filter: false"],
        ),
        (
            "explain (costs off) select * from (select 1 as a where false) s,"
            " generate_series(1,2) g",
            ["Result", "  One-Time Filter: false"],
        ),
    ],
)
def test_a_from_less_subquery_of_another_shape_is_pulled_up(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each is a `Subquery Scan` (an unpriced one), a `Nested Loop` of two,
    or, beside a function, `Filter: false` on its scan (RP-2134)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2134")
def test_a_from_less_subquery_under_an_aggregate_is_pulled_up(rust_pg: Any) -> None:
    """The Aggregate read the subquery through a `Subquery Scan`
    (RP-2134); it reads its Result since RP-2140."""
    query = "explain (costs off) select count(*) from (select 1 as a) s"
    assert _plan(rust_pg, query) == ["Aggregate", "  ->  Result"]


_ANALYZE = "explain (costs off, analyze, timing off, summary off)"


@pytest.mark.backlog_fixed("RP-2131")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select 1 where 1 = (select 1)",
            [
                "Result",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
            ],
        ),
        (
            "explain select 1 where 1 = (select 1)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain (costs off) select 1 where not exists (select 1)",
            [
                "Result",
                "  One-Time Filter: (NOT $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
            ],
        ),
        (
            "explain select 1 where (select 1) is null",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  One-Time Filter: ($0 IS NULL)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select (select 5) where 1 < (select 2)",
            [
                "Result  (cost=0.02..0.03 rows=1 width=4)",
                "  One-Time Filter: (1 < $1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain verbose select 1 as x where (select 2) > 1",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  Output: 1",
                "  One-Time Filter: ($0 > 1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (costs off) select 1 where 1 = (select 1) and 2 > 1 and (select 3) > 0",
            [
                "Result",
                "  One-Time Filter: ((1 = $0) AND ($1 > 0))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  InitPlan 2 (returns $1)",
                "    ->  Result",
            ],
        ),
        (
            "explain (costs off) select 1 where 1 = (select 1) and 1 = 2",
            ["Result", "  One-Time Filter: false"],
        ),
        (
            "explain (costs off) select 1 where 1 = (select 1) and null",
            ["Result", "  One-Time Filter: false"],
        ),
        (
            "explain (costs off) select * from generate_series(1,3) g where g = (select 2)",
            [
                "Function Scan on generate_series g",
                "  Filter: (g = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
            ],
        ),
        (
            "explain select * from generate_series(1,3) g where g = (select 2)",
            [
                "Function Scan on generate_series g  (cost=0.01..0.05 rows=1 width=4)",
                "  Filter: (g = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select * from generate_series(1,3) g where g > (select 1) and g < 3",
            [
                "Function Scan on generate_series g  (cost=0.01..0.06 rows=1 width=4)",
                "  Filter: ((g > $0) AND (g < 3))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
    ],
)
def test_an_initplan_over_a_from_less_or_function_scan_is_drawn(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """A FROM-less WHERE's sublink answered 0A000 `SubLink is not supported
    yet`, and a Function Scan printed `Filter: (g = ( SELECT 2))` with no
    InitPlan (RP-2131). The WHERE's constant conjuncts fold first
    (`eval_const_expressions`): a false or NULL one is the whole qual, its
    sublinks never planned."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2131")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            f"{_ANALYZE} select 1 where 1 = (select 1)",
            [
                "Result (actual rows=1 loops=1)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            f"{_ANALYZE} select 1 where 1 = (select 2)",
            [
                "Result (actual rows=0 loops=1)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            f"{_ANALYZE} select (select 3) where 1 = (select 2)",
            [
                "Result (actual rows=0 loops=1)",
                "  One-Time Filter: (1 = $1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (never executed)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            f"{_ANALYZE} select 1 where exists (select 1)",
            [
                "Result (actual rows=1 loops=1)",
                "  One-Time Filter: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            f"{_ANALYZE} select exists (select 1)",
            [
                "Result (actual rows=1 loops=1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            f"{_ANALYZE} select exists (select 1 where false)",
            [
                "Result (actual rows=1 loops=1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=0 loops=1)",
                "          One-Time Filter: false",
            ],
        ),
    ],
)
def test_a_from_less_initplan_under_analyze(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each answered 0A000 `SubLink is not supported yet` (RP-2131). A
    FROM-less WHERE's InitPlan runs once for its `One-Time Filter`, and a
    select list's not at all where the filter removed the row."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2131")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select exists (select 1 group by 1)",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select exists (select 1 limit all)",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select exists (select 1 group by grouping sets ((1)))",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
    ],
)
def test_an_exists_kept_whole_or_simplified_is_an_initplan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each answered 0A000 `SubLink is not supported yet` (RP-2131):
    `simplify_EXISTS_query` drops a plain GROUP BY and a NULL LIMIT, and a
    query it keeps whole is planned as written."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2141")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select 1 where null::boolean and now() is not null",
            ["Result  (cost=0.00..0.01 rows=1 width=4)", "  One-Time Filter: false"],
        ),
        (
            "explain select 1 where 1 = 2 and now() is not null",
            ["Result  (cost=0.00..0.01 rows=1 width=4)", "  One-Time Filter: false"],
        ),
    ],
)
def test_a_false_conjunct_beside_a_stable_call_is_false(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The Result printed no `One-Time Filter` (RP-2141): the qual was
    priced whole, and the stable call left it unpriced. Its constant
    conjuncts fold first (`eval_const_expressions`), and a false or NULL
    one beside the rest is the whole qual."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2131")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            f"{_ANALYZE} select * from generate_series(1,3) g where g = (select 2)",
            [
                "Function Scan on generate_series g (actual rows=1 loops=1)",
                "  Filter: (g = $0)",
                "  Rows Removed by Filter: 2",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
    ],
)
def test_a_function_scan_initplan_under_analyze(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It answers 0A000 `SubLink is not supported yet` (RP-2131): when a
    Function Scan's filter first runs its InitPlan is not modelled."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2137")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select * from unnest(array[1,2]) u where u = 2",
            ["Function Scan on unnest u", "  Filter: (u = 2)"],
        ),
        (
            "explain (costs off) select * from jsonb_array_elements('[1,2]') j where j::text = '1'",
            [
                "Function Scan on jsonb_array_elements j",
                "  Filter: ((value)::text = '1'::text)",
            ],
        ),
        (
            "explain select * from unnest(array[1,2]) u",
            ["Function Scan on unnest u  (cost=0.00..0.02 rows=2 width=4)"],
        ),
    ],
)
def test_a_function_answered_at_plan_time_draws_its_filter(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The scan prints no Filter and is priced at zeros (RP-2137)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2138")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select * from generate_series(1,3) g where now() is not null",
            [
                "Result",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Function Scan on generate_series g",
            ],
        ),
        (
            "explain select * from generate_series(1,3) g where exists (select 1)",
            [
                "Result  (cost=0.01..0.04 rows=3 width=4)",
                "  One-Time Filter: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=0)",
                "  ->  Function Scan on generate_series g  (cost=0.01..0.04 rows=3 width=4)",
            ],
        ),
        (
            "explain select 1 where now() is not null",
            [
                "Result  (cost=0.00..0.01 rows=1 width=4)",
                "  One-Time Filter: (now() IS NOT NULL)",
            ],
        ),
    ],
)
def test_a_qual_reading_no_column_gates_the_scan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The qual was the scan's `Filter`, or with no FROM was dropped
    (RP-2138); `create_gating_plan` puts a pseudo-constant qual in a
    `Result` over the scan, or keeps it as the Result's. Over a table:
    `tests/backlog/test_rp_gating_qual.py`."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2139")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select * from generate_series(1,3) g where g = 2 order by g desc",
            ["Function Scan on generate_series g", "  Filter: (g = 2)"],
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
    ],
)
def test_a_function_column_equated_with_a_constant_sorts_nothing(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """A `Sort` by `g` was drawn over the scan (RP-2139); the pathkey is
    redundant (`pathkey_is_redundant`)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2140")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain (costs off) select count(*)", ["Aggregate", "  ->  Result"]),
        (
            "explain select count(*)",
            [
                "Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain select sum(1), max(2)",
            [
                "Aggregate  (cost=0.01..0.03 rows=1 width=12)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain verbose select count(*)",
            [
                "Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "  Output: count(*)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain select count(*) where 1 = 2",
            [
                "Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
                "        One-Time Filter: false",
            ],
        ),
        (
            "explain select count(*) where null",
            [
                "Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
                "        One-Time Filter: NULL::boolean",
            ],
        ),
        (
            "explain verbose select count(*) where current_setting('nope', true) <> ''",
            [
                "Aggregate  (cost=0.02..0.03 rows=1 width=8)",
                "  Output: count(*)",
                "  ->  Result  (cost=0.01..0.01 rows=1 width=0)",
                "        One-Time Filter: (current_setting('nope'::text, true) <> ''::text)",
            ],
        ),
        (
            "explain (costs off) select exists (select count(*))",
            [
                "Result",
                "  InitPlan 1 (returns $0)",
                "    ->  Aggregate",
                "          ->  Result",
            ],
        ),
        (
            "explain (verbose, costs off) select (select count(*))",
            [
                "Result",
                "  Output: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Aggregate",
                "          Output: count(*)",
                "          ->  Result",
            ],
        ),
    ],
)
def test_a_from_less_aggregate_reads_a_result(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The Aggregate read a `Subquery Scan on *one*` over the Result, priced
    at zeros (RP-2140): `over_one_row`'s derived table, which PostgreSQL
    never has. Its Result is `select where <the WHERE>`'s, gated and priced
    as `create_result_path` makes it, and the Agg's `Output` is its target
    list."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1566")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select count(*) having count(*) > 0",
            [
                "Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "  Filter: (count(*) > 0)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain select 1 having count(*) > 0",
            [
                "Aggregate  (cost=0.01..0.02 rows=1 width=4)",
                "  Filter: (count(*) > 0)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain select count(*) having false",
            [
                "Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "  Filter: false",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
                "        One-Time Filter: false",
            ],
        ),
    ],
)
def test_a_from_less_having_is_the_aggregates_filter(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The HAVING printed no `Filter` and the Aggregate was unpriced, under
    a `Subquery Scan on __grp` (or `*grp*`) where its select list did not
    name the aggregate (RP-1566): the HAVING is the Agg's qual, priced by
    `cost_agg`, and one with no aggregate also gates the Result."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2142")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select count(*) limit 1",
            [
                "Limit  (cost=0.01..0.02 rows=1 width=8)",
                "  ->  Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "        ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain (verbose, costs off) select count(*) limit 1",
            [
                "Limit",
                "  Output: (count(*))",
                "  ->  Aggregate",
                "        Output: count(*)",
                "        ->  Result",
            ],
        ),
    ],
)
def test_a_plain_aggregate_under_a_limit_is_priced(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Every node was priced at zeros (RP-2142): the Limit is
    `adjust_limit_rows_costs` over the Aggregate's one row."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2142")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select count(*) order by 1",
            [
                "Sort  (cost=0.03..0.04 rows=1 width=8)",
                "  Sort Key: (count(*))",
                "  ->  Aggregate  (cost=0.01..0.02 rows=1 width=8)",
                "        ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
    ],
)
def test_a_plain_aggregate_under_an_order_by_is_priced(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The Sort reads the Aggregate through a `Subquery Scan on __agg`,
    every node at zeros (RP-2142)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2144")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select sum(g) from generate_series(1,3) g",
            [
                "Aggregate  (cost=0.04..0.05 rows=1 width=8)",
                "  ->  Function Scan on generate_series g  (cost=0.00..0.03 rows=3 width=4)",
            ],
        ),
        (
            "explain select count(*) from generate_series(1,3) limit 1",
            [
                "Limit  (cost=0.04..0.05 rows=1 width=8)",
                "  ->  Aggregate  (cost=0.04..0.05 rows=1 width=8)",
                "        ->  Function Scan on generate_series  (cost=0.00..0.03 rows=3 width=0)",
            ],
        ),
        (
            "explain select count(*) from generate_series(1,3) g where g > 1",
            [
                "Aggregate  (cost=0.04..0.05 rows=1 width=8)",
                "  ->  Function Scan on generate_series g  (cost=0.00..0.04 rows=1 width=0)",
                "        Filter: (g > 1)",
            ],
        ),
        (
            "explain select avg(x) from generate_series(1,100) as t(x)",
            [
                "Aggregate  (cost=1.25..1.26 rows=1 width=32)",
                "  ->  Function Scan on generate_series t  (cost=0.00..1.00 rows=100 width=4)",
            ],
        ),
        (
            "explain select count(*) from generate_series(1::bigint,5) g",
            [
                "Aggregate  (cost=0.07..0.07 rows=1 width=8)",
                "  ->  Function Scan on generate_series g  (cost=0.00..0.05 rows=5 width=0)",
            ],
        ),
        (
            "explain select sum(g) from generate_series(1,10) g where g > 3 and g < 8",
            [
                "Aggregate  (cost=0.15..0.17 rows=1 width=8)",
                "  ->  Function Scan on generate_series g  (cost=0.00..0.15 rows=1 width=4)",
                "        Filter: ((g > 3) AND (g < 8))",
            ],
        ),
    ],
)
def test_an_aggregate_over_a_series_reads_its_scan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The Aggregate was priced at zeros over `generate_series` read through
    a `Subquery Scan` of the series (RP-2144): it reads the Function Scan,
    `cost_functionscan`, itself."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2144")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select count(*) from unnest(array[1,2])",
            [
                "Aggregate  (cost=0.03..0.04 rows=1 width=8)",
                "  ->  Function Scan on unnest  (cost=0.00..0.02 rows=2 width=0)",
            ],
        ),
        (
            "explain select g, count(*) from generate_series(1,3) g group by g",
            [
                "HashAggregate  (cost=0.05..0.08 rows=3 width=12)",
                "  Group Key: g",
                "  ->  Function Scan on generate_series g  (cost=0.00..0.03 rows=3 width=4)",
            ],
        ),
        (
            "explain verbose select sum(g) from generate_series(1,3) g",
            [
                "Aggregate  (cost=0.04..0.05 rows=1 width=8)",
                "  Output: sum(g)",
                "  ->  Function Scan on pg_catalog.generate_series g"
                "  (cost=0.00..0.03 rows=3 width=4)",
                "        Output: g",
                "        Function Call: generate_series(1, 3)",
            ],
        ),
        (
            "explain select count(*) from generate_series(1,10) g where g % 2 = 0",
            [
                "Aggregate  (cost=0.15..0.17 rows=1 width=8)",
                "  ->  Function Scan on generate_series g  (cost=0.00..0.15 rows=1 width=0)",
                "        Filter: ((g % 2) = 0)",
            ],
        ),
    ],
)
def test_an_aggregate_over_a_function_reads_its_scan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The Aggregate was priced at zeros: over `unnest`, grouped or under
    VERBOSE over a series, or over a series whose WHERE was not priced, which
    read it through a `Subquery Scan` (RP-2144)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2143")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select string_agg('a', ',')",
            [
                "Aggregate  (cost=0.02..0.03 rows=1 width=32)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain verbose select string_agg('a', ',')",
            [
                "Aggregate  (cost=0.02..0.03 rows=1 width=32)",
                "  Output: string_agg('a'::text, ','::text)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain select string_agg('a', ','), string_agg('a', ';')",
            [
                "Aggregate  (cost=0.02..0.03 rows=1 width=64)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain select string_agg('a', ',') limit 1",
            [
                "Limit  (cost=0.02..0.03 rows=1 width=32)",
                "  ->  Aggregate  (cost=0.02..0.03 rows=1 width=32)",
                "        ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
    ],
)
def test_a_two_argument_aggregate_is_priced(query: str, expected: list[str], rust_pg: Any) -> None:
    """The Aggregate was priced at zeros (RP-2143): `agg_clause_costs_of`
    resolved no `string_agg`, whose separator is its second argument."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2131")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select exists (select 1)",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select not exists (select 1)",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain verbose select exists (select 1)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=0)",
            ],
        ),
        (
            "explain select exists (select 1), (select 2)",
            [
                "Result  (cost=0.02..0.03 rows=1 width=5)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=0)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
    ],
)
def test_a_select_list_exists_is_an_initplan(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each answered 0A000 `SubLink is not supported yet` (RP-2131): an
    EXISTS in the select list is an InitPlan of the subquery
    `simplify_EXISTS_query` leaves, its target list dropped (`width=0`)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2135")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain verbose select", ["Result  (cost=0.00..0.01 rows=1 width=0)"]),
    ],
)
def test_an_empty_target_list_prints_no_output(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It printed an empty `Output:` line (RP-2135); `show_plan_tlist`
    prints nothing for an empty target list."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2136")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (verbose, costs off) select 1 + (select 2)",
            [
                "Result",
                "  Output: (1 + $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose, costs off) select not (select true)",
            [
                "Result",
                "  Output: (NOT $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: true",
            ],
        ),
    ],
)
def test_a_select_list_initplan_is_drawn_verbose(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """They printed `Output: NULL::integer` / `NULL::boolean`: the select
    list's constant, folded with the parameter's NULL stand-in, not the
    expression over `$0` (RP-2136)."""
    assert _plan(rust_pg, query) == expected
