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
            "explain (costs off) select count(*) from (select 1 as a) s",
            ["Aggregate", "  ->  Result"],
        ),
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


@pytest.mark.backlog("RP-2131")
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
            "explain (costs off) select * from generate_series(1,3) g where g = (select 2)",
            [
                "Function Scan on generate_series g",
                "  Filter: (g = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
            ],
        ),
    ],
)
def test_an_initplan_over_a_from_less_or_function_scan_is_drawn(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The first answers 0A000 `SubLink is not supported yet`; the second
    prints `Filter: (g = ( SELECT 2))` with no InitPlan (RP-2131)."""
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


@pytest.mark.backlog("RP-2136")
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
    """They print `Output: NULL::integer` / `NULL::boolean`: the select
    list's constant, folded with the parameter's NULL stand-in, not the
    expression over `$0` (RP-2136)."""
    assert _plan(rust_pg, query) == expected
