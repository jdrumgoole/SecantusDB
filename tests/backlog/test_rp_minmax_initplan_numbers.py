"""A select-list InitPlan whose subquery is a `min` or a `max` read from an
index holds that aggregate's own InitPlan (RP-2073). `build_minmax_path`
runs while the subquery is planned, before the InitPlan around it is made,
so the inner one is numbered first, and every InitPlan after them moves up.
Its output Param is made once every aggregate has its path and before that
path competes with the plain Aggregate (`preprocess_minmax_aggregates`), so
one that loses still moves the Params after it, not the plan numbers.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan, _rows


@pytest.mark.backlog_fixed("RP-2073")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a, (select max(a) from k) as x from e",
            [
                "Seq Scan on e  (cost=0.33..15.33 rows=1000 width=8)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain select (select max(a) from k), (select 1)",
            [
                "Result  (cost=0.34..0.35 rows=1 width=8)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select (select 1), (select max(a) from k)",
            [
                "Result  (cost=0.34..0.35 rows=1 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 2 (returns $1)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain select (select min(a) from k), (select max(a) from k)",
            [
                "Result  (cost=0.66..0.67 rows=1 width=8)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
                "  InitPlan 4 (returns $3)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 3 (returns $2)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k k_1"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain select (select max(a) from k) from e where a = (select 2)",
            [
                "Seq Scan on e  (cost=0.34..17.84 rows=1 width=4)",
                "  Filter: (a = $2)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 where 1 = (select max(a) from k)",
            [
                "Result  (cost=0.33..0.34 rows=1 width=4)",
                "  One-Time Filter: (1 = $1)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain select (select max(a) from k where a < (select 5))",
            [
                "Result  (cost=0.35..0.36 rows=1 width=4)",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.34..0.35 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          InitPlan 2 (returns $1)",
                "            ->  Limit  (cost=0.28..0.33 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..19.93 rows=333 width=4)",
                "                        Index Cond: ((a IS NOT NULL) AND (a < $0))",
            ],
        ),
        (
            "explain select (select max(a) from k) + 1 from e",
            [
                "Seq Scan on e  (cost=0.33..17.83 rows=1000 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain select a, (select min(a) from k), (select max(a) from u) from e",
            [
                "Seq Scan on e  (cost=0.66..15.66 rows=1000 width=12)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
                "  InitPlan 4 (returns $3)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 3 (returns $2)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using u_a on u"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain select (select max(a) from h), (select max(a) from k)",
            [
                "Result  (cost=0.34..0.35 rows=1 width=12)",
                "  InitPlan 1 (returns $1)",
                "    ->  Aggregate  (cost=0.00..0.01 rows=1 width=8)",
                "          ->  Seq Scan on h  (cost=0.00..0.00 rows=1 width=8)",
                "  InitPlan 3 (returns $3)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 2 (returns $2)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain select (select max(a) from k), a from e order by b limit 2",
            [
                "Limit  (cost=25.33..25.34 rows=2 width=11)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan Backward using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
                "  ->  Sort  (cost=25.00..27.50 rows=1000 width=11)",
                "        Sort Key: e.b",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=11)",
            ],
        ),
        (
            "explain select b, (select min(a) from k) from e where a = (select 7)",
            [
                "Seq Scan on e  (cost=0.34..17.84 rows=1 width=7)",
                "  Filter: (a = $2)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.32..0.33 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
                "                  ->  Index Only Scan using k_pkey on k"
                "  (cost=0.28..45.77 rows=1000 width=4)",
                "                        Index Cond: (a IS NOT NULL)",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
    ],
)
def test_a_minmax_initplan_inside_an_initplan_is_numbered_first(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Both were numbered `InitPlan 1 (returns $0)`, and the InitPlans after
    them one too low (RP-2073)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2073")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("select (select max(a) from k), (select 1)", [(1000, 1)]),
        ("select (select 1), (select min(a) from k)", [(1, 1)]),
        ("select a, (select max(a) from k) from e where a = (select 2)", [(2, 1000)]),
    ],
)
def test_rows_beside_a_minmax_initplan(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """Only EXPLAIN numbers them: the statement answers as before."""
    assert _rows(rust_pg, query) == expected
