"""What working RP-303 (a cancel late in a named Parse) found: plans EXPLAIN
draws differently for statements whose rows already match PostgreSQL's.

Every answer here was measured on PostgreSQL 15.20; the statements read no
table, so none needs objects.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan


@pytest.mark.backlog("RP-2132")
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
    """It prints `Subquery Scan` over the subquery's `Result` (RP-2132)."""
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
            "explain (costs off) select exists (select 1)",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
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
    """The first two answer 0A000 `SubLink is not supported yet`; the third
    prints `Filter: (g = ( SELECT 2))` with no InitPlan (RP-2131)."""
    assert _plan(rust_pg, query) == expected
