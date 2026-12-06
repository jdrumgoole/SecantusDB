"""What working RP-1750 (a view read alone, pulled up) found: the plans
EXPLAIN still draws differently around a pulled-up subquery or view, whose
rows already match PostgreSQL's.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), with the objects of
`test_rp_explain_costs.py`'s `_REMOVABLE` (`kv` is the view `select * from
k`).
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan


@pytest.mark.backlog("RP-2095")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a from kv order by b",
            [
                "Sort  (cost=64.83..67.33 rows=1000 width=7)",
                "  Sort Key: k.b",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain select a from (select * from k) s order by b",
            [
                "Sort  (cost=64.83..67.33 rows=1000 width=7)",
                "  Sort Key: k.b",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain verbose select a from kv",
            [
                "Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=4)",
                "  Output: k.a",
            ],
        ),
        (
            "explain select b, count(*) from kv group by b",
            [
                "HashAggregate  (cost=20.00..20.10 rows=10 width=11)",
                "  Group Key: k.b",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
            ],
        ),
    ],
)
def test_a_pulled_up_subquerys_keys_are_qualified(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each prints its keys and outputs bare (RP-2095)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2096")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a from kv where a in (select a from k)",
            [
                "Hash Join  (cost=27.50..45.14 rows=1000 width=4)",
                "  Hash Cond: (k.a = k_1.a)",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
                "        ->  Seq Scan on k k_1  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select a from (select * from k) s where a in (select a from k)",
            [
                "Hash Join  (cost=27.50..45.14 rows=1000 width=4)",
                "  Hash Cond: (k.a = k_1.a)",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
                "        ->  Seq Scan on k k_1  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain (costs off) select a from kv where a = (select 3)",
            [
                "Index Only Scan using k_pkey on k",
                "  Index Cond: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
            ],
        ),
    ],
)
def test_a_subquery_under_a_where_sublink_is_pulled_up(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each prints a zero `Subquery Scan` over its table (RP-2096)."""
    assert _plan(rust_pg, query) == expected
