"""EXPLAIN of a `SELECT ... FOR UPDATE` around its LockRows (RP-1748): the
shapes the LockRows is drawn over that are still not PostgreSQL's plan.

`preprocess_rowmarks` gives every base relation of the query level a row
mark, and `preprocess_targetlist` adds each mark's junk column to the target
list: a table's `ctid`, any other relation's whole row (`ROW_MARK_COPY`).
`grouping_planner` puts the LockRows over the plan, below its Limit.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan


@pytest.mark.backlog_fixed("RP-2088")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (analyze, costs off, timing off, summary off)"
            " select a from e where a < 4 for update",
            [
                "LockRows (actual rows=3 loops=1)",
                "  ->  Seq Scan on e (actual rows=3 loops=1)",
                "        Filter: (a < 4)",
                "        Rows Removed by Filter: 997",
            ],
        ),
    ],
)
def test_a_locked_scan_counts_the_rows_its_filter_removed(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The Seq Scan printed no `Rows Removed by Filter` under a lock
    (RP-2088): a LockRows returns every row its scan does, but for one it
    skips as locked, so the count is the unlocked scan's."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2089")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select * from (select a from e) s for update",
            [
                "LockRows  (cost=0.00..25.00 rows=1000 width=10)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
        (
            "explain select a from kv for update",
            [
                "LockRows  (cost=0.00..25.00 rows=1000 width=10)",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
        (
            "explain select * from (select a from e limit 5) s for update",
            [
                "LockRows  (cost=0.00..0.22 rows=5 width=32)",
                "  ->  Subquery Scan on s  (cost=0.00..0.17 rows=5 width=32)",
                "        ->  Limit  (cost=0.00..0.12 rows=5 width=10)",
                "              ->  LockRows  (cost=0.00..25.00 rows=1000 width=10)",
                "                    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
    ],
)
def test_a_locked_subquery_is_pulled_up(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each prints a `Subquery Scan` priced at zeros under the LockRows
    (RP-2089)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2090")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a from e where a in (select a from k) for update",
            [
                "LockRows  (cost=27.50..55.14 rows=1000 width=16)",
                "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=16)",
                "        Hash Cond: (e.a = k.a)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=10)",
                "        ->  Hash  (cost=15.00..15.00 rows=1000 width=10)",
                "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
        (
            "explain select e.a, k.b from e join k on e.a = k.a order by e.a limit 3 for update",
            [
                "Limit  (cost=0.28..45.49 rows=3 width=19)",
                "  ->  LockRows  (cost=0.28..15070.77 rows=1000 width=19)",
                "        ->  Nested Loop  (cost=0.28..15060.77 rows=1000 width=19)",
                "              Join Filter: (e.a = k.a)",
                "              ->  Index Scan using k_pkey on k"
                "  (cost=0.28..43.27 rows=1000 width=13)",
                "              ->  Materialize  (cost=0.00..20.00 rows=1000 width=10)",
                "                    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
        (
            "explain select * from e, generate_series(1,3) g for update of e",
            [
                "LockRows  (cost=0.00..85.03 rows=3000 width=45)",
                "  ->  Nested Loop  (cost=0.00..55.03 rows=3000 width=45)",
                "        ->  Function Scan on generate_series g  (cost=0.00..0.03 rows=3 width=32)",
                "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=13)",
                "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=13)",
            ],
        ),
    ],
)
def test_a_locked_join_is_priced(query: str, expected: list[str], rust_pg: Any) -> None:
    """The semi join prints `Seq Scan on e` with `Filter: (...)`, the
    others their joins in another order, each priced at zeros (RP-2090)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2091")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (verbose, costs off) select e.a from e join k on e.a = k.a for update",
            [
                "LockRows",
                "  Output: e.a, e.ctid, k.ctid",
                "  ->  Hash Join",
                "        Output: e.a, e.ctid, k.ctid",
                "        Inner Unique: true",
                "        Hash Cond: (e.a = k.a)",
                "        ->  Seq Scan on public.e",
                "              Output: e.a, e.ctid",
                "        ->  Hash",
                "              Output: k.ctid, k.a",
                "              ->  Seq Scan on public.k",
                "                    Output: k.ctid, k.a",
            ],
        ),
    ],
)
def test_a_locked_joins_lists_carry_each_ctid(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each list prints without the `ctid`s, and `e`'s scan its physical
    target list `e.a, e.b` (RP-2091)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2092")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain with c as materialized (select a from e)"
            " select c.a from c join k on c.a = k.a for update of k",
            [
                "LockRows  (cost=42.50..75.14 rows=1000 width=38)",
                "  CTE c",
                "    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Hash Join  (cost=27.50..50.14 rows=1000 width=38)",
                "        Hash Cond: (c.a = k.a)",
                "        ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=32)",
                "        ->  Hash  (cost=15.00..15.00 rows=1000 width=10)",
                "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
    ],
)
def test_a_locked_cte_scan_carries_its_whole_row(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The CTE Scan prints `width=4` and the join `width=10` (RP-2092)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2093")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (analyze, costs off, timing off, summary off)"
            " select a from e order by a limit 2 for update",
            [
                "Limit (actual rows=2 loops=1)",
                "  ->  LockRows (actual rows=2 loops=1)",
                "        ->  Sort (actual rows=2 loops=1)",
                "              Sort Key: a",
                "              Sort Method: quicksort  Memory: 79kB",
                "              ->  Seq Scan on e (actual rows=1000 loops=1)",
            ],
        ),
    ],
)
def test_a_locked_sort_is_counted(query: str, expected: list[str], rust_pg: Any) -> None:
    """The LockRows, the Sort and the scan print no counts (RP-2093)."""
    assert _plan(rust_pg, query) == expected
