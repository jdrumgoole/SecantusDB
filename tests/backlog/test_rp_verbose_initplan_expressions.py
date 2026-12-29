"""EXPLAIN VERBOSE prints an expression over an InitPlan's Param as the
expression (RP-2136): `1 + (select 2)` is `Output: (1 + $0)`, not the
select list's constant folded through a NULL stand-in. PostgreSQL runs
`eval_const_expressions` before `SS_process_sublinks` (`preprocess_expression`),
so an AND / OR arm a constant decides goes before its sublink is planned:
`(select true) and false` is `false` with no InitPlan, and its sublink is
never run, so `select (select 1/0) > 0 and false` answers `false`.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan, _rows


@pytest.mark.backlog_fixed("RP-2136")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (verbose) select 1 + (select 2)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  Output: (1 + $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose) select not (select true)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: (NOT $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
            ],
        ),
        (
            "explain (verbose) select (select 2) + (select 3), (select 4) * 2",
            [
                "Result  (cost=0.03..0.04 rows=1 width=8)",
                "  Output: ($0 + $1), ($2 * 2)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 3",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 4",
            ],
        ),
        (
            "explain (verbose) select 1 + 1, 1 + (select 2)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=8)",
                "  Output: 2, (1 + $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose) select (1 + 1) + (select 2)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  Output: (2 + $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose) select -(select 2)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  Output: (- $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose) select (select 2) is null",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: ($0 IS NULL)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose) select (select 2) in (1, 2)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: ($0 = ANY ('{1,2}'::integer[]))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose) select case when (select true) then 1 else 2 end",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  Output: CASE WHEN $0 THEN 1 ELSE 2 END",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
            ],
        ),
        (
            "explain (verbose, costs off) select (select 'a') || 'b' || 'c'",
            [
                "Result",
                "  Output: (($0 || 'b'::text) || 'c'::text)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 'a'::text",
            ],
        ),
        (
            "explain (verbose, costs off) select (select 2)::bigint + 1",
            [
                "Result",
                "  Output: (($0)::bigint + 1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose) select (select true) and true",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
            ],
        ),
        (
            "explain (verbose) select (select true) and (1 = 1)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
            ],
        ),
        (
            "explain (verbose) select (select true) and null",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: ($0 AND NULL::boolean)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
            ],
        ),
        (
            "explain (verbose) select (select true) and false",
            [
                "Result  (cost=0.00..0.01 rows=1 width=1)",
                "  Output: false",
            ],
        ),
        (
            "explain (verbose) select (select true) or (false and (select false))",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  Output: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
            ],
        ),
        (
            "explain (verbose) select (select true) and true and (select false)",
            [
                "Result  (cost=0.02..0.03 rows=1 width=1)",
                "  Output: ($0 AND $1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: false",
            ],
        ),
        (
            "explain (verbose) select 1 where (select true) or false",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  Output: 1",
                "  One-Time Filter: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
                "          Output: true",
            ],
        ),
        (
            "explain (verbose) select a + (select 2) from e",
            [
                "Seq Scan on public.e  (cost=0.01..17.51 rows=1000 width=4)",
                "  Output: (e.a + $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 2",
            ],
        ),
        (
            "explain (verbose, costs off) select a > 1 and true, (select true) and a > 1 from e",
            [
                "Seq Scan on public.e",
                "  Output: (e.a > 1), ($0 AND (e.a > 1))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: true",
            ],
        ),
        (
            "explain select 1 + (select 2)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select (select true) and false",
            [
                "Result  (cost=0.00..0.01 rows=1 width=1)",
            ],
        ),
        (
            "explain select (select true) or (false and (select false))",
            [
                "Result  (cost=0.01..0.02 rows=1 width=1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
            ],
        ),
        (
            "explain select 1 where (select true) or false",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  One-Time Filter: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=1)",
            ],
        ),
    ],
)
def test_an_expression_over_an_initplan_param_is_drawn(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """They printed the select list folded through the Param's NULL
    stand-in (`Output: NULL::integer`), and kept an AND / OR arm a
    constant decides, with its InitPlan (RP-2136)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2136")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "select 1 + (select 2), not (select true), (select 2) + (1 + 1), -(select 2)",
            [(3, False, 4, -2)],
        ),
        (
            "select (select true) and true, (select true) and null, (select false) or null",
            [(True, None, None)],
        ),
        ("select (select 1/0) > 0 and false", [(False,)]),
        ("select (select 1/0) > 0 or true", [(True,)]),
        ("select (select 1/0) > 0 and false as named", [(False,)]),
        ("select x from (select (select 1/0) > 0 and false as x) s", [(False,)]),
        ("select a from e where (select 1/0) > 0 and false", []),
        ("select a from e where a = 1 or ((select 1/0) > 0 and false)", [(1,)]),
        ("select count(*) from e having (select 1/0) > 0 and false", []),
        (
            "select a from e where exists (select 1 where (select 1/0) > 0 and false) or a = 2",
            [(2,)],
        ),
        ("with c as (select (select 1/0) > 0 or true as v) select v from c", [(True,)]),
        ("select 1 where (select 1/0) > 0 and false", []),
    ],
)
def test_a_sublink_in_an_arm_a_constant_decides_is_never_run(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """A sublink in an arm a constant decided ran anyway: `(select 1/0) > 0
    and false` raised division by zero (RP-2136)."""
    assert _rows(rust_pg, query) == expected
