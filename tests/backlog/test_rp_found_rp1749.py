"""What working RP-1749 (a UNION ALL arm's second scan of one table) found:
the order a set operation's scans are named in, and what EXPLAIN still
draws differently around a set operation.

`select_rtable_names_for_explain` names the range table `set_plan_references`
flattens: the query's own entries first, each UNION ALL arm
`pull_up_simple_union_all` pulled up among them, then each subquery planned
on its own (a Subquery Scan's, an arm that is not one relation's scan) as
the plan is walked.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), with the objects of
`test_rp_explain_costs.py`'s `_PULLED`.
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_explain_costs import _PULLED, fresh_db, run


def _plan(rust_pg: Any, query: str) -> list[str]:
    return run(fresh_db(_dsn(rust_pg)), _PULLED, query)


@pytest.mark.backlog_fixed("RP-1749")
@pytest.mark.parametrize(
    ("query", "scans"),
    [
        (
            "explain (costs off) select a from e union all select a from e"
            " union all select a from e",
            ["Seq Scan on e", "Seq Scan on e e_1", "Seq Scan on e e_2"],
        ),
        (
            "explain (costs off) select a from e union all select a from k"
            " union all select a from e",
            ["Seq Scan on e", "Seq Scan on k", "Seq Scan on e e_1"],
        ),
        # A LIMIT's arm is planned on its own, its relations named after
        # the pulled-up arms'.
        (
            "explain (costs off) select a from e union all (select a from e limit 2)"
            " union all select a from e",
            ["Seq Scan on e", "Seq Scan on e e_2", "Seq Scan on e e_1"],
        ),
        # So is a join's, though it comes first.
        (
            "explain (costs off) select e.a from e join k on e.a = k.a union all select a from e",
            ["Seq Scan on e e_1", "Seq Scan on k", "Seq Scan on e"],
        ),
        # And a security barrier view's body.
        (
            "explain (costs off) select * from kvs union all select * from k",
            ["Seq Scan on k k_1", "Seq Scan on k"],
        ),
        (
            "explain (costs off) select a from e union select a from e",
            ["Seq Scan on e", "Seq Scan on e e_1"],
        ),
    ],
)
def test_each_scan_is_named_in_range_table_order(
    query: str, scans: list[str], rust_pg: Any
) -> None:
    """Every scan of `e` was `Seq Scan on e` (RP-1749). The plans' shapes
    around them differ still (RP-2087); their scans are compared here."""
    plan = _plan(rust_pg, query)
    assert [line.split("->  ")[-1].strip() for line in plan if "Seq Scan on" in line] == scans


@pytest.mark.backlog_fixed("RP-2086")
def test_a_json_append_counts_its_removed_subplans(rust_pg: Any) -> None:
    """`ExplainMissingMembers` prints `Subplans Removed` for every Append in
    the structured formats; the server printed none (RP-2086)."""
    plan = json.loads(
        _plan(
            rust_pg,
            "explain (costs off, format json) select a from e union all select a from k",
        )[0]
    )[0]["Plan"]
    assert list(plan) == [
        "Node Type",
        "Parallel Aware",
        "Async Capable",
        "Subplans Removed",
        "Plans",
    ]
    assert plan["Subplans Removed"] == 0


@pytest.mark.backlog("RP-2087")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select a from e union select a from k",
            [
                "HashAggregate",
                "  Group Key: e.a",
                "  ->  Append",
                "        ->  Seq Scan on e",
                "        ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) select a from e intersect select a from k",
            [
                "HashSetOp Intersect",
                "  ->  Append",
                '        ->  Subquery Scan on "*SELECT* 1"',
                "              ->  Seq Scan on e",
                '        ->  Subquery Scan on "*SELECT* 2"',
                "              ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) select a from e except select a from k",
            [
                "HashSetOp Except",
                "  ->  Append",
                '        ->  Subquery Scan on "*SELECT* 1"',
                "              ->  Seq Scan on e",
                '        ->  Subquery Scan on "*SELECT* 2"',
                "              ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) select a from e union all select a from k limit 3",
            ["Limit", "  ->  Append", "        ->  Seq Scan on e", "        ->  Seq Scan on k"],
        ),
        (
            "explain (costs off) select a, b from e union all select a, b from e order by 1",
            [
                "Sort",
                "  Sort Key: e.a",
                "  ->  Append",
                "        ->  Seq Scan on e",
                "        ->  Seq Scan on e e_1",
            ],
        ),
        (
            "explain (costs off) select a from e union all select a from k"
            " union all select a from u",
            ["Append", "  ->  Seq Scan on e", "  ->  Seq Scan on k", "  ->  Seq Scan on u"],
        ),
        (
            "explain (costs off) select * from (select a from e union all select a from e) s"
            " where a = 1",
            [
                "Append",
                "  ->  Seq Scan on e",
                "        Filter: (a = 1)",
                "  ->  Seq Scan on e e_1",
                "        Filter: (a = 1)",
            ],
        ),
        (
            "explain (verbose, costs off) select a from e union all select a from k",
            [
                "Append",
                "  ->  Seq Scan on public.e",
                "        Output: e.a",
                "  ->  Seq Scan on public.k",
                "        Output: k.a",
            ],
        ),
    ],
)
def test_a_set_operation_is_drawn_as_postgresql_draws_it(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each is a bare Append of the two sides (RP-2087)."""
    assert _plan(rust_pg, query) == expected
