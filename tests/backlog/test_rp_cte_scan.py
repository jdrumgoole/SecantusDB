"""A CTE PostgreSQL does not inline is a CTE Scan (RP-1158), and what is
left of drawing one (RP-1330, RP-1331, RP-1332).

`SS_process_ctes` inlines a CTE only when `inline_cte`'s test holds: not
MATERIALIZED, read once (or NOT MATERIALIZED), and no volatile call in its
body. Any other is planned once as the InitPlan `CTE <name>`, and every
reference is a `CTE Scan` reading the rows it made, so a volatile call in
the body is evaluated once for all of them.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_explain_costs import _REMOVABLE, fresh_db, run


def _plan(rust_pg: Any, query: str) -> list[str]:
    """The plan's lines, or the error's SQLSTATE and message."""
    try:
        return run(fresh_db(_dsn(rust_pg)), _REMOVABLE, query)
    except psycopg.Error as e:
        return [f"ERROR {e.sqlstate}: {e}"]


def _rows(rust_pg: Any, query: str) -> list[tuple[Any, ...]]:
    with psycopg.connect(fresh_db(_dsn(rust_pg))) as c:
        try:
            for s in _REMOVABLE:
                c.execute(s)
            return list(c.execute(query).fetchall())
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-1158")
@pytest.mark.parametrize(
    "query",
    [
        # Read twice: never inlined, so one random() for both references.
        "with c as (select random() r) select x.r = y.r from c x, c y",
        # MATERIALIZED, read from two scalar subqueries.
        "with c as materialized (select random() r) select (select r from c) = (select r from c)",
        # Read from a scalar subquery and the FROM list.
        "with c as (select random() r) select (select r from c) = c.r from c",
        # Renamed by the CTE's column list and by a reference's alias.
        "with c (p) as (select random()) select x.p = y.q from c x, c y(q)",
        # Inside a scalar subquery of its own.
        "select (with c as (select random() r) select x.r = y.r from c x, c y)",
    ],
)
def test_a_cte_read_twice_runs_once(query: str, rust_pg: Any) -> None:
    """Each reference ran the CTE's body again, so `random()` differed
    between them and PostgreSQL's `true` was `false` (RP-1158)."""
    assert _rows(rust_pg, query) == [(True,)]


@pytest.mark.backlog_fixed("RP-1158")
def test_a_cte_runs_again_in_each_execution(rust_pg: Any) -> None:
    """A prepared statement's CTE runs once per execution, not once per
    plan (RP-1158)."""
    query = "with c as (select random() r) select x.r, x.r = y.r from c x, c y"
    with psycopg.connect(fresh_db(_dsn(rust_pg))) as c:
        got = [c.execute(query, prepare=True).fetchone() for _ in range(4)]
    assert all(same for _, same in got)
    assert len({r for r, _ in got}) == 4


@pytest.mark.backlog_fixed("RP-1158")
def test_a_correlated_cte_runs_per_outer_row(rust_pg: Any) -> None:
    """A CTE inside a correlated subquery runs for each outer row, read
    twice there (RP-1158)."""
    query = (
        "select t.a, (with c as (select t.a * 10 as v, random() r) "
        "select x.v + y.v from c x, c y) from k t where t.a < 4 order by 1"
    )
    assert _rows(rust_pg, query) == [(1, 20), (2, 40), (3, 60)]


@pytest.mark.backlog_fixed("RP-1158")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) with c as materialized (select a from k) select * from c",
            ["CTE Scan on c", "  CTE c", "    ->  Seq Scan on k"],
        ),
        (
            "explain (costs off) with c as materialized (select * from k) select * from c "
            "where a = 1",
            ["CTE Scan on c", "  Filter: (a = 1)", "  CTE c", "    ->  Seq Scan on k"],
        ),
        (
            "explain (costs off) with c (x, y) as materialized (select * from k) select * "
            "from c where x = 1 and y = 'v1'",
            [
                "CTE Scan on c",
                "  Filter: ((x = 1) AND (y = 'v1'::text))",
                "  CTE c",
                "    ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) with c as (select a from k) select * from c x, c y",
            [
                "Nested Loop",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  ->  CTE Scan on c x",
                "  ->  CTE Scan on c y",
            ],
        ),
        (
            "explain (costs off) with c as materialized (select 1 as a) select e.b from e "
            "join c on c.a = e.a",
            [
                "Hash Join",
                "  Hash Cond: (e.a = c.a)",
                "  CTE c",
                "    ->  Result",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  CTE Scan on c",
            ],
        ),
    ],
)
def test_a_cte_not_inlined_is_a_cte_scan(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each reference was a `Subquery Scan` over the body, a join over
    one had no `Hash Cond`, and a CTE read twice was drawn as two scans of
    its table (RP-1158)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-1330")
def test_a_cte_scan_is_priced(rust_pg: Any) -> None:
    """A CTE Scan and its CTE's plan print zeros (RP-1330)."""
    assert _plan(rust_pg, "explain with c as materialized (select a from k) select * from c") == [
        "CTE Scan on c  (cost=15.00..35.00 rows=1000 width=4)",
        "  CTE c",
        "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
    ]


@pytest.mark.backlog("RP-1330")
def test_a_join_of_two_cte_scans_is_a_merge_join(rust_pg: Any) -> None:
    """Without the CTE Scans' estimates the join is a Hash Join with no
    condition (RP-1330)."""
    query = "explain (costs off) with c as (select a from k) select * from c x, c y where x.a = y.a"
    assert _plan(rust_pg, query) == [
        "Merge Join",
        "  Merge Cond: (x.a = y.a)",
        "  CTE c",
        "    ->  Seq Scan on k",
        "  ->  Sort",
        "        Sort Key: x.a",
        "        ->  CTE Scan on c x",
        "  ->  Sort",
        "        Sort Key: y.a",
        "        ->  CTE Scan on c y",
    ]


@pytest.mark.backlog("RP-1331")
def test_a_sort_over_a_cte_scan_qualifies_its_key(rust_pg: Any) -> None:
    """The Sort Key prints `a` (RP-1331)."""
    query = (
        "explain (costs off) with c as materialized (select * from k) select * from c "
        "order by a limit 2"
    )
    assert _plan(rust_pg, query) == [
        "Limit",
        "  CTE c",
        "    ->  Seq Scan on k",
        "  ->  Sort",
        "        Sort Key: c.a",
        "        ->  CTE Scan on c",
    ]


@pytest.mark.backlog("RP-1331")
def test_an_on_conjunct_over_a_cte_alone_filters_its_scan(rust_pg: Any) -> None:
    """The nullable side's conjunct is printed nowhere (RP-1331)."""
    query = (
        "explain (costs off) with c as materialized (select 1 as a) select e.b from e "
        "left join c x on x.a = e.a and x.a > 0"
    )
    assert _plan(rust_pg, query) == [
        "Hash Left Join",
        "  Hash Cond: (e.a = x.a)",
        "  CTE c",
        "    ->  Result",
        "  ->  Seq Scan on e",
        "  ->  Hash",
        "        ->  CTE Scan on c x",
        "              Filter: (a > 0)",
    ]


@pytest.mark.backlog("RP-1332")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select (select 1)",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) select a, (select 1) from e",
            ["Seq Scan on e", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
    ],
)
def test_a_select_list_scalar_subquery_is_an_initplan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The FROM-less one is 0A000; the other prints no InitPlan (RP-1332)."""
    assert _plan(rust_pg, query) == expected
