"""A WHERE conjunct that reads no column of the one relation it filters --
`now() is not null`, `current_user = 'postgres'`, `1 = (select 1)`,
`exists (select 1)` -- is a pseudoconstant (`is_pseudo_constant_clause`):
`create_gating_plan` puts it on a `Result` over the scan as its `One-Time
Filter`, a sublink in it an InitPlan the Result carries (RP-2138).

The scan's cost counts the qual once, at startup (`cost_qual_eval` of a
pseudoconstant RestrictInfo in `get_restriction_qual_cost`); its row
estimate does not (`clause_selectivity` skips it); an index scan charges
none (`extract_nonindex_conditions`). `SS_charge_for_initplans` charges
the InitPlans to the final path, which is the scan when nothing is drawn
over it.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan, _rows


@pytest.mark.backlog_fixed("RP-2138")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select * from e where now() is not null",
            [
                "Result  (cost=0.00..15.00 rows=1000 width=7)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select a from e where now() is not null",
            [
                "Result  (cost=0.00..15.00 rows=1000 width=4)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select * from e where now() is not null and a > 990",
            [
                "Result  (cost=0.00..17.50 rows=10 width=7)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=10 width=7)",
                "        Filter: (a > 990)",
            ],
        ),
        (
            "explain select * from e x where now() is not null and x.a = 1",
            [
                "Result  (cost=0.00..17.50 rows=1 width=7)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Seq Scan on e x  (cost=0.00..17.50 rows=1 width=7)",
                "        Filter: (a = 1)",
            ],
        ),
        (
            "explain select * from e where current_user = 'postgres'",
            [
                "Result  (cost=0.01..15.01 rows=1000 width=7)",
                "  One-Time Filter: (CURRENT_USER = 'postgres'::name)",
                "  ->  Seq Scan on e  (cost=0.01..15.01 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where current_date is not null and b = 'v3'",
            [
                "Result  (cost=0.00..17.50 rows=100 width=7)",
                "  One-Time Filter: (CURRENT_DATE IS NOT NULL)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
                "        Filter: (b = 'v3'::text)",
            ],
        ),
        (
            "explain select * from e where 1 = (select 1)",
            [
                "Result  (cost=0.01..15.01 rows=1000 width=7)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.01..15.01 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where (select true)",
            [
                "Result  (cost=0.01..15.01 rows=1000 width=7)",
                "  One-Time Filter: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "  ->  Seq Scan on e  (cost=0.01..15.01 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where not (select false)",
            [
                "Result  (cost=0.01..15.01 rows=1000 width=7)",
                "  One-Time Filter: (NOT $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "  ->  Seq Scan on e  (cost=0.01..15.01 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where exists (select 1)",
            [
                "Result  (cost=0.01..15.01 rows=1000 width=7)",
                "  One-Time Filter: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=0)",
                "  ->  Seq Scan on e  (cost=0.01..15.01 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where exists (select 1 from k where k.b = 'v1')",
            [
                "Result  (cost=0.17..15.18 rows=1000 width=7)",
                "  One-Time Filter: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=0)",
                "          Filter: (b = 'v1'::text)",
                "  ->  Seq Scan on e  (cost=0.17..15.18 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where 1 = (select 1) and 2 = (select 2)",
            [
                "Result  (cost=0.03..15.03 rows=1000 width=7)",
                "  One-Time Filter: ((1 = $0) AND (2 = $1))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.03..15.03 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where a > 990 and 1 = (select 1)",
            [
                "Result  (cost=0.01..17.51 rows=10 width=7)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.01..17.51 rows=10 width=7)",
                "        Filter: (a > 990)",
            ],
        ),
        (
            "explain select a + 1 from e where 1 = (select 1)",
            [
                "Result  (cost=0.01..17.51 rows=1000 width=4)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select a + 1 from e where now() is not null",
            [
                "Result  (cost=0.00..17.50 rows=1000 width=4)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select count(*) from e where now() is not null",
            [
                "Aggregate  (cost=17.50..17.51 rows=1 width=8)",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=0)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=0)",
            ],
        ),
        (
            "explain select a, count(*) from e where now() is not null group by a",
            [
                "HashAggregate  (cost=20.00..30.00 rows=1000 width=12)",
                "  Group Key: a",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=4)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select distinct b from e where now() is not null",
            [
                "HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
                "  Group Key: b",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=3)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
            ],
        ),
        (
            "explain select * from e where now() is not null order by b",
            [
                "Sort  (cost=64.83..67.33 rows=1000 width=7)",
                "  Sort Key: b",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=7)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where now() is not null order by b limit 3",
            [
                "Limit  (cost=27.93..27.93 rows=3 width=7)",
                "  ->  Sort  (cost=27.93..30.43 rows=1000 width=7)",
                "        Sort Key: b",
                "        ->  Result  (cost=0.00..15.00 rows=1000 width=7)",
                "              One-Time Filter: (now() IS NOT NULL)",
                "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where now() is not null limit 5",
            [
                "Limit  (cost=0.00..0.08 rows=5 width=7)",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=7)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where now() is not null for update",
            [
                "LockRows  (cost=0.00..25.00 rows=1000 width=13)",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=13)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=13)",
            ],
        ),
        (
            "explain select * from e where 1 = (select 1) order by a",
            [
                "Sort  (cost=64.84..67.34 rows=1000 width=7)",
                "  Sort Key: e.a",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=7)",
                "        One-Time Filter: (1 = $0)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select b, row_number() over () from e where now() is not null",
            [
                "WindowAgg  (cost=0.00..27.50 rows=1000 width=11)",
                "  ->  Result  (cost=0.00..15.00 rows=1000 width=3)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
            ],
        ),
        (
            "explain select * from k where now() is not null order by a",
            [
                "Result  (cost=0.28..43.27 rows=1000 width=7)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from k where now() is not null and a = 3",
            [
                "Result  (cost=0.28..8.29 rows=1 width=7)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
                "        Index Cond: (a = 3)",
            ],
        ),
        (
            "explain select * from k where now() is not null and a < 30",
            [
                "Result  (cost=0.28..8.78 rows=29 width=7)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Index Scan using k_pkey on k  (cost=0.28..8.78 rows=29 width=7)",
                "        Index Cond: (a < 30)",
            ],
        ),
        (
            "explain select * from k where 1 = (select 1) and a < 30",
            [
                "Result  (cost=0.29..8.79 rows=29 width=7)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Index Scan using k_pkey on k  (cost=0.29..8.79 rows=29 width=7)",
                "        Index Cond: (a < 30)",
            ],
        ),
        (
            "explain select * from k where now() is not null order by a limit 2",
            [
                "Limit  (cost=0.28..0.36 rows=2 width=7)",
                "  ->  Result  (cost=0.28..43.27 rows=1000 width=7)",
                "        One-Time Filter: (now() IS NOT NULL)",
                "        ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from kv where now() is not null",
            [
                "Result  (cost=0.00..15.00 rows=1000 width=7)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from u where pg_backend_pid() > 0 and a = 5",
            [
                "Result  (cost=0.28..8.29 rows=1 width=6)",
                "  One-Time Filter: (pg_backend_pid() > 0)",
                "  ->  Index Scan using u_a on u  (cost=0.28..8.29 rows=1 width=6)",
                "        Index Cond: (a = 5)",
            ],
        ),
        (
            "explain select * from e where now() is null",
            [
                "Result  (cost=0.00..15.00 rows=1000 width=7)",
                "  One-Time Filter: (now() IS NULL)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where (now() is not null) and (current_user = 'postgres')",
            [
                "Result  (cost=0.01..15.01 rows=1000 width=7)",
                "  One-Time Filter: ((now() IS NOT NULL) AND (CURRENT_USER = 'postgres'::name))",
                "  ->  Seq Scan on e  (cost=0.01..15.01 rows=1000 width=7)",
            ],
        ),
        (
            "explain select * from e where now() is not null or current_user = 'x'",
            [
                "Result  (cost=0.01..15.01 rows=1000 width=7)",
                "  One-Time Filter: ((now() IS NOT NULL) OR (CURRENT_USER = 'x'::name))",
                "  ->  Seq Scan on e  (cost=0.01..15.01 rows=1000 width=7)",
            ],
        ),
    ],
)
def test_a_pseudoconstant_conjunct_gates_a_table_scan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It was the scan's `Filter`, the plan unpriced, or the sublink
    written out in it (RP-2138)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2138")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select * from generate_series(1,3) g where now() is not null",
            [
                "Result  (cost=0.01..0.03 rows=3 width=4)",
                "  One-Time Filter: (now() IS NOT NULL)",
                "  ->  Function Scan on generate_series g  (cost=0.01..0.03 rows=3 width=4)",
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
            "explain select * from generate_series(1,3) g where 1 = (select 1) and g > 1",
            [
                "Result  (cost=0.01..0.05 rows=1 width=4)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Function Scan on generate_series g  (cost=0.01..0.05 rows=1 width=4)",
                "        Filter: (g > 1)",
            ],
        ),
        (
            "explain select 1 where now() is not null",
            [
                "Result  (cost=0.00..0.01 rows=1 width=4)",
                "  One-Time Filter: (now() IS NOT NULL)",
            ],
        ),
        (
            "explain select 1 where 1 = (select 1) and 2 = (select 2)",
            [
                "Result  (cost=0.03..0.04 rows=1 width=4)",
                "  One-Time Filter: ((1 = $0) AND (2 = $1))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 where current_user = 'postgres'",
            [
                "Result  (cost=0.01..0.01 rows=1 width=4)",
                "  One-Time Filter: (CURRENT_USER = 'postgres'::name)",
            ],
        ),
    ],
)
def test_a_pseudoconstant_conjunct_gates_a_function_scan_or_no_from(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Over a FROM function, and with no FROM, where two InitPlans' gating
    qual was priced without its operators (RP-2138)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2138")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("select count(*) from e where now() is not null", [(1000,)]),
        ("select count(*) from e where 1 = (select 2)", [(0,)]),
        ("select a from e where 1 = (select 1) and a > 997 order by a", [(998,), (999,), (1000,)]),
        ("select a from k where now() is null", []),
        (
            "select a from k where exists (select 1 from e where e.a = 5) and a < 3 order by a",
            [(1,), (2,)],
        ),
        ("select g from generate_series(1,3) g where 1 = (select 1) and g > 1", [(2,), (3,)]),
    ],
)
def test_rows_under_a_pseudoconstant_conjunct(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """Only EXPLAIN plans the gate: the statement runs as written."""
    assert _rows(rust_pg, query) == expected
