"""What working RP-1747 (an ORDER BY of a constant) found: the plans
EXPLAIN still draws differently where a constant's pathkey is dropped,
whose rows already match PostgreSQL's.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), with the objects of
`test_rp_explain_costs.py`'s `_REMOVABLE`.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan


@pytest.mark.backlog_fixed("RP-2071")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select a, 1 as x from e order by x fetch first 1 rows with ties",
            ["Limit", "  ->  Seq Scan on e"],
        ),
    ],
)
def test_with_ties_over_a_constant_key_sorts_nothing(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """A Limit straight over the scan: the constant's pathkey is dropped (RP-2071)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2072")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select distinct a, 1 as x from e order by x",
            ["HashAggregate", "  Group Key: 1, a", "  ->  Seq Scan on e"],
        ),
    ],
)
def test_a_distinct_ordered_by_a_constant_is_a_hashaggregate(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It prints `Unique` over a `Sort` by `(1), a` (RP-2072)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2073")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select a, (select max(a) from k) as x from e",
            [
                "Seq Scan on e",
                "  InitPlan 2 (returns $1)",
                "    ->  Result",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit",
                "                  ->  Index Only Scan Backward using k_pkey on k",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
    ],
)
def test_a_select_list_minmax_initplan_is_numbered_after_its_own(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It numbered both `InitPlan 1 (returns $0)` (RP-2073); the other
    shapes: `tests/backlog/test_rp_minmax_initplan_numbers.py`."""
    assert _plan(rust_pg, query) == expected
