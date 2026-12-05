"""What working RP-1745 (a constant beside an aggregate) found: the plans
EXPLAIN still draws differently around a grouping, whose rows already
match PostgreSQL's.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), with the objects of
`test_rp_explain_costs.py`'s `_REMOVABLE`.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan


@pytest.mark.backlog("RP-2065")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select count(*), 1 from e",
            [
                "Aggregate  (cost=17.50..17.51 rows=1 width=12)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=0)",
            ],
        ),
        (
            "explain select count(*) + 1 from e",
            [
                "Aggregate  (cost=17.50..17.51 rows=1 width=8)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=0)",
            ],
        ),
        (
            "explain select 1 from e group by a",
            [
                "HashAggregate  (cost=17.50..27.50 rows=1000 width=8)",
                "  Group Key: a",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
    ],
)
def test_a_computed_target_entry_is_priced(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each prints zeros on every node (RP-2065)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2066")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select a, count(*) + 1 from e group by a order by a",
            [
                "GroupAggregate",
                "  Group Key: a",
                "  ->  Sort",
                "        Sort Key: a",
                "        ->  Seq Scan on e",
            ],
        ),
        (
            "explain (costs off) select a, 7 from e group by a order by a",
            [
                "Group",
                "  Group Key: a",
                "  ->  Sort",
                "        Sort Key: a",
                "        ->  Seq Scan on e",
            ],
        ),
        (
            "explain (costs off) select a from e group by a order by a",
            [
                "Group",
                "  Group Key: a",
                "  ->  Sort",
                "        Sort Key: a",
                "        ->  Seq Scan on e",
            ],
        ),
    ],
)
def test_an_ordered_grouping_node(query: str, expected: list[str], rust_pg: Any) -> None:
    """The first two print a Sort over a HashAggregate, the third a
    GroupAggregate (RP-2066)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2067")
def test_an_order_by_of_a_constant_beside_an_aggregate(rust_pg: Any) -> None:
    """Prints a Sort on `(1)` over `Subquery Scan on __agg` (RP-2067)."""
    assert _plan(rust_pg, "explain (costs off) select count(*), 1 c from e order by c") == [
        "Aggregate",
        "  ->  Seq Scan on e",
    ]


@pytest.mark.backlog("RP-2068")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select distinct 1 from e group by a",
            ["Unique", "  ->  HashAggregate", "        Group Key: a", "        ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) select distinct count(*) from e group by a",
            [
                "HashAggregate",
                "  Group Key: count(*)",
                "  ->  HashAggregate",
                "        Group Key: a",
                "        ->  Seq Scan on e",
            ],
        ),
    ],
)
def test_a_distinct_over_a_grouping(query: str, expected: list[str], rust_pg: Any) -> None:
    """The first prints `Subquery Scan on __don` under the Unique, the
    second the inner HashAggregate alone (RP-2068)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2069")
def test_a_rollup_is_a_mixed_aggregate(rust_pg: Any) -> None:
    """Prints a HashAggregate on `a` (RP-2069)."""
    assert _plan(rust_pg, "explain (costs off) select count(*) from e group by rollup(a)") == [
        "MixedAggregate",
        "  Hash Key: a",
        "  Group Key: ()",
        "  ->  Seq Scan on e",
    ]
