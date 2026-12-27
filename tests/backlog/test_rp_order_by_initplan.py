"""An ORDER BY key holding a sublink is planned as PostgreSQL plans it
(RP-2061). A key that matches no select-list entry is a resjunk target entry
(`findTargetlistEntrySQL99`), so `SS_process_sublinks` makes an uncorrelated
scalar or EXISTS sublink in it an InitPlan, numbered after the select
list's and before the WHERE clause's, and the key becomes its output
parameter. A key that is then pseudoconstant has its pathkey dropped
(`make_pathkeys_for_sortclauses`, `pathkey_is_redundant`): the Sort is by
the other keys, or there is none. The resjunk entry stays in the target
list, so it is in the scan's width, its cost and its VERBOSE Output.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_explain_costs import fresh_db, run

_SETUP = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table k (a int primary key, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
    "analyze k",
]


def _rows(rust_pg: Any, query: str) -> list[tuple[Any, ...]]:
    with psycopg.connect(fresh_db(_dsn(rust_pg))) as c:
        try:
            for s in _SETUP:
                c.execute(s)
            return list(c.execute(query).fetchall())
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-2061")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select (select 1) from e order by (select 1) limit 1",
            ["Limit", "  InitPlan 1 (returns $0)", "    ->  Result", "  ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) select a from e order by (select 1 where false)",
            [
                "Seq Scan on e",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          One-Time Filter: false",
            ],
        ),
        (
            "explain (costs off) select a from e order by (select 1)",
            ["Seq Scan on e", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select a from e order by (select 1) limit 2",
            ["Limit", "  InitPlan 1 (returns $0)", "    ->  Result", "  ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) select a from e order by (select 1), a",
            [
                "Sort",
                "  Sort Key: e.a",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
            ],
        ),
        (
            "explain (costs off) select a from e order by a + (select 1)",
            [
                "Sort",
                "  Sort Key: ((e.a + $0))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
            ],
        ),
        (
            "explain (costs off) select a from e order by a, (select 1) desc",
            [
                "Sort",
                "  Sort Key: e.a",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
            ],
        ),
        (
            "explain (costs off) select a from e order by exists (select 1 from k)",
            ["Seq Scan on e", "  InitPlan 1 (returns $0)", "    ->  Seq Scan on k"],
        ),
        (
            "explain (costs off) select a from e where a < (select 5) order by (select 1)",
            [
                "Seq Scan on e",
                "  Filter: (a < $1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  InitPlan 2 (returns $1)",
                "    ->  Result",
            ],
        ),
        (
            "explain (costs off) select a from e where a < 10 order by (select max(a) from k)",
            [
                "Seq Scan on e",
                "  Filter: (a < 10)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result",
                "          InitPlan 1 (returns $0)",
                "            ->  Limit",
                "                  ->  Index Only Scan Backward using k_pkey on k",
                "                        Index Cond: (a IS NOT NULL)",
            ],
        ),
        (
            "explain (costs off) select a from k order by (select 1), a",
            ["Index Only Scan using k_pkey on k", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select a, (select 2) from e order by (select 1)",
            [
                "Seq Scan on e",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  InitPlan 2 (returns $1)",
                "    ->  Result",
            ],
        ),
        (
            "explain (costs off) select a, (select 2) from e order by (select 2)",
            ["Seq Scan on e", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select a, (select 2) x from e order by x",
            ["Seq Scan on e", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select b from e order by (select true) and false, b",
            ["Sort", "  Sort Key: b", "  ->  Seq Scan on e"],
        ),
        (
            "explain (verbose, costs off) select a from e order by (select 1)",
            [
                "Seq Scan on public.e",
                "  Output: e.a, $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
            ],
        ),
        (
            "explain (verbose, costs off) select a from e order by a + (select 1) limit 2",
            [
                "Limit",
                "  Output: e.a, ((e.a + $0))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
                "  ->  Sort",
                "        Output: e.a, ((e.a + $0))",
                "        Sort Key: ((e.a + $0))",
                "        ->  Seq Scan on public.e",
                "              Output: e.a, (e.a + $0)",
            ],
        ),
        (
            "explain (verbose, costs off) select a from e order by (select 1), b",
            [
                "Sort",
                "  Output: e.a, ($0), e.b",
                "  Sort Key: e.b",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
                "  ->  Seq Scan on public.e",
                "        Output: e.a, $0, e.b",
            ],
        ),
        (
            "explain (verbose, costs off) select a from e order by (select 1) + 1, b limit 2",
            [
                "Limit",
                "  Output: e.a, (($0 + 1)), e.b",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
                "  ->  Sort",
                "        Output: e.a, (($0 + 1)), e.b",
                "        Sort Key: e.b",
                "        ->  Seq Scan on public.e",
                "              Output: e.a, ($0 + 1), e.b",
            ],
        ),
        (
            "explain select a from e order by (select 1)",
            [
                "Seq Scan on e  (cost=0.01..15.01 rows=1000 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a from e order by (select 1), a limit 3",
            [
                "Limit  (cost=27.93..27.94 rows=3 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Sort  (cost=27.92..30.42 rows=1000 width=8)",
                "        Sort Key: e.a",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=8)",
            ],
        ),
    ],
)
def test_an_order_by_sublink_is_an_initplan(query: str, expected: list[str], rust_pg: Any) -> None:
    """The plan PostgreSQL draws: the InitPlan, and a Sort only by the keys
    that are not pseudoconstant."""
    assert run(fresh_db(_dsn(rust_pg)), _SETUP, query) == expected


@pytest.mark.backlog_fixed("RP-2061")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("select a from e order by (select 0) - a limit 2", [(1000,), (999,)]),
        ("select a from e order by (select 1) limit 0", []),
        ("select a from e order by (select 1), a limit 3", [(1,), (2,), (3,)]),
        ("select a from e order by a + (select 1) desc limit 3", [(1000,), (999,), (998,)]),
        (
            "select a from e where a < 4 order by (select k.b from k where k.a = e.a) desc, a",
            [(3,), (2,), (1,)],
        ),
        ("select a, (select 2) from e order by (select 2), a limit 2", [(1, 2), (2, 2)]),
        ("select b from e order by (select true) and false, b limit 1", [("v0",)]),
    ],
)
def test_an_order_by_sublink_orders_the_rows(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """The rows PostgreSQL returns, in its order."""
    assert _rows(rust_pg, query) == expected
