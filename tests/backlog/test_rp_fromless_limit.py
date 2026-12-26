"""A FROM-less SELECT's LIMIT or OFFSET is a Limit over its Result
(RP-2063): `create_limit_path` puts one over the one-row Result wherever
`limit_needed` holds (a non-NULL count, or an OFFSET other than 0), priced
by `adjust_limit_rows_costs` from `preprocess_limit`'s estimates, and the
InitPlans move up to it. A subquery in a LIMIT or an OFFSET, which no
clause resolved, was typed as text and refused.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan, _rows


@pytest.mark.backlog_fixed("RP-2063")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select 1 limit 1",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain (verbose) select 1 limit 1",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  Output: 1",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "        Output: 1",
            ],
        ),
        (
            "explain select 1 offset 1",
            [
                "Limit  (cost=0.01..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 limit 0",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 limit null",
            [
                "Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 limit 1 offset 0",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 limit all",
            [
                "Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 offset 0",
            [
                "Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1, 'x' limit 5 offset 2",
            [
                "Limit  (cost=0.01..0.02 rows=1 width=36)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=36)",
            ],
        ),
        (
            "explain select 1 where false limit 1",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "        One-Time Filter: false",
            ],
        ),
        (
            "explain select 1 where 1 = 2 limit 1",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "        One-Time Filter: false",
            ],
        ),
        (
            "explain select (select 2) limit 1",
            [
                "Limit  (cost=0.01..0.02 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 order by 1 limit 1",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 fetch first 1 rows only",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 fetch first 1 rows with ties",
            [
                "ERROR 42601: WITH TIES cannot be specified without ORDER BY clause",
            ],
        ),
        (
            "explain select 1 + 1 as v limit 2",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select now() limit 1",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=8)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=8)",
            ],
        ),
        (
            "explain select 1 where 1 = (select 1) limit 1",
            [
                "Limit  (cost=0.01..0.02 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "        One-Time Filter: (1 = $0)",
            ],
        ),
        (
            "explain select 1 limit 2.5",
            [
                "Limit  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select (select 1 limit 1)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Limit  (cost=0.00..0.01 rows=1 width=4)",
                "          ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select (select 1 offset 0), (select 2 limit 1 offset 1)",
            [
                "Result  (cost=0.03..0.04 rows=1 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Limit  (cost=0.01..0.02 rows=1 width=4)",
                "          ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select 1 where 1 = (select 1 limit 1)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  One-Time Filter: (1 = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Limit  (cost=0.00..0.01 rows=1 width=4)",
                "          ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain (verbose) select (select 1 limit 1)",
            [
                "Result  (cost=0.01..0.02 rows=1 width=4)",
                "  Output: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Limit  (cost=0.00..0.01 rows=1 width=4)",
                "          Output: 1",
                "          ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "                Output: 1",
            ],
        ),
        (
            "explain select a, (select 2 limit 1) from e",
            [
                "Seq Scan on e  (cost=0.01..15.01 rows=1000 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Limit  (cost=0.00..0.01 rows=1 width=4)",
                "          ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
    ],
)
def test_a_from_less_limit_is_a_limit_node(query: str, expected: list[str], rust_pg: Any) -> None:
    """They drew the Result alone, the LIMIT folded into whether it
    returns its row (RP-2063)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2063")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("select 1 limit 1", [(1,)]),
        ("select 1 limit 0", []),
        ("select 1 offset 1", []),
        ("select 1 limit null", [(1,)]),
        ("select 1 limit 2.5", [(1,)]),
        ("select (select 1 limit 1), (select 2 limit 1 offset 1)", [(1, None)]),
        ("select 1 limit (select 1)", [(1,)]),
        ("select 1 limit (select 2::bigint)", [(1,)]),
        ("select 1 limit (select null::int)", [(1,)]),
        ("select a from e order by a limit (select 2)", [(1,), (2,)]),
        ("select a from e order by a offset (select 998)", [(999,), (1000,)]),
        ("select a from e order by a limit (select 1) offset (select 3)", [(4,)]),
    ],
)
def test_rows_under_a_limit(query: str, expected: list[tuple[Any, ...]], rust_pg: Any) -> None:
    """A subquery in a LIMIT or an OFFSET was refused: "argument of LIMIT
    must be type bigint, not type text" (found working RP-2063)."""
    assert _rows(rust_pg, query) == expected
