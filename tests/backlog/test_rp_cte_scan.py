"""A CTE PostgreSQL does not inline is a CTE Scan (RP-1158), priced with
the joins over it (RP-1330), its plan's Sort and Group Keys prefixed
(RP-1331), and what is left of drawing one.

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


@pytest.mark.backlog_fixed("RP-1330")
def test_a_cte_scan_is_priced(rust_pg: Any) -> None:
    """A CTE Scan and its CTE's plan printed zeros (RP-1330): the body is
    planned as the statement it is, `cost_ctescan` prices the scan from its
    rows, and the top node pays for the CTE's plan."""
    assert _plan(rust_pg, "explain with c as materialized (select a from k) select * from c") == [
        "CTE Scan on c  (cost=15.00..35.00 rows=1000 width=4)",
        "  CTE c",
        "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
    ]


@pytest.mark.backlog_fixed("RP-1330")
def test_a_join_of_two_cte_scans_is_a_merge_join(rust_pg: Any) -> None:
    """Without the CTE Scans' estimates the join was a Hash Join with no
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


@pytest.mark.backlog_fixed("RP-1330")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        # The body's own path and quals, a width from the types.
        (
            "explain with c as materialized (select a, b from k where a < 10) select b from c",
            [
                "CTE Scan on c  (cost=8.43..8.61 rows=9 width=32)",
                "  CTE c",
                "    ->  Index Scan using k_pkey on k  (cost=0.28..8.43 rows=9 width=7)",
                "          Index Cond: (a < 10)",
            ],
        ),
        # The merge join's costs, the CTE's plan paid for once.
        (
            "explain with c as (select a from k) select * from c x, c y where x.a = y.a",
            [
                "Merge Join  (cost=154.66..234.66 rows=5000 width=8)",
                "  Merge Cond: (x.a = y.a)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Sort  (cost=69.83..72.33 rows=1000 width=4)",
                "        Sort Key: x.a",
                "        ->  CTE Scan on c x  (cost=0.00..20.00 rows=1000 width=4)",
                "  ->  Sort  (cost=69.83..72.33 rows=1000 width=4)",
                "        Sort Key: y.a",
                "        ->  CTE Scan on c y  (cost=0.00..20.00 rows=1000 width=4)",
            ],
        ),
        # A LEFT join hashing its preserved table is the right join.
        (
            "explain with c as materialized (select a, b from k) select e.b, c.b from e "
            "left join c on c.a = e.a",
            [
                "Hash Right Join  (cost=42.50..76.25 rows=1000 width=35)",
                "  Hash Cond: (c.a = e.a)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=36)",
                "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        # A CTE of one row is the side hashed.
        (
            "explain with c as materialized (select 1 as a) select e.b from e join c on c.a = e.a",
            [
                "Hash Join  (cost=0.04..18.80 rows=1 width=3)",
                "  Hash Cond: (e.a = c.a)",
                "  CTE c",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  Hash  (cost=0.02..0.02 rows=1 width=4)",
                "        ->  CTE Scan on c  (cost=0.00..0.02 rows=1 width=4)",
            ],
        ),
        # Two CTEs, the smaller hashed; a comma join of a CTE and a table.
        (
            "explain with c as materialized (select a, b from k where a < 20), d as "
            "materialized (select a from e) select c.b from c join d on c.a = d.a",
            [
                "Hash Join  (cost=24.23..48.92 rows=95 width=32)",
                "  Hash Cond: (d.a = c.a)",
                "  CTE c",
                "    ->  Index Scan using k_pkey on k  (cost=0.28..8.61 rows=19 width=7)",
                "          Index Cond: (a < 20)",
                "  CTE d",
                "    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  CTE Scan on d  (cost=0.00..20.00 rows=1000 width=4)",
                "  ->  Hash  (cost=0.38..0.38 rows=19 width=36)",
                "        ->  CTE Scan on c  (cost=0.00..0.38 rows=19 width=36)",
            ],
        ),
        (
            "explain with c as materialized (select b from k) select x.b from c x join e "
            "on x.b = e.b",
            [
                "Merge Join  (cost=149.66..229.66 rows=5000 width=32)",
                "  Merge Cond: (x.b = e.b)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
                "  ->  Sort  (cost=69.83..72.33 rows=1000 width=32)",
                "        Sort Key: x.b",
                "        ->  CTE Scan on c x  (cost=0.00..20.00 rows=1000 width=32)",
                "  ->  Sort  (cost=64.83..67.33 rows=1000 width=3)",
                "        Sort Key: e.b",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
            ],
        ),
    ],
)
def test_a_join_over_a_cte_scan_is_priced(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each printed zeros on a `Hash Join` drawn as written (RP-1330): the
    join's paths are weighed with the CTE Scan's rows, its key without
    statistics."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1735")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain with c as materialized (select a from k) select * from c where a = 1",
            [
                "CTE Scan on c  (cost=15.00..37.50 rows=5 width=4)",
                "  Filter: (a = 1)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain with c as materialized (select a from k) select count(*) from c",
            [
                "Aggregate  (cost=37.50..37.51 rows=1 width=8)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=0)",
            ],
        ),
        (
            "explain with c as materialized (select a from k) select a from c order by a",
            [
                "Sort  (cost=84.83..87.33 rows=1000 width=4)",
                "  Sort Key: c.a",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=4)",
            ],
        ),
        # Two conjuncts: an inequality's `DEFAULT_INEQ_SEL` and an
        # equality's one over the default 200 distinct values.
        (
            "explain with c as materialized (select a, b from k) select * from c "
            "where a < 5 and b = 'x'",
            [
                "CTE Scan on c  (cost=15.00..40.00 rows=2 width=36)",
                "  Filter: ((a < 5) AND (b = 'x'::text))",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        # A range on one column: `DEFAULT_RANGE_INEQ_SEL`.
        (
            "explain with c as materialized (select a, b from k) select * from c "
            "where a > 1 and a < 5",
            [
                "CTE Scan on c  (cost=15.00..40.00 rows=5 width=36)",
                "  Filter: ((a > 1) AND (a < 5))",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        # A CTE of 19 rows has 19 distinct values a column.
        (
            "explain with c as materialized (select a, b from k where a < 20) select * from c "
            "where a = 3",
            [
                "CTE Scan on c  (cost=8.61..9.04 rows=1 width=36)",
                "  Filter: (a = 3)",
                "  CTE c",
                "    ->  Index Scan using k_pkey on k  (cost=0.28..8.61 rows=19 width=7)",
                "          Index Cond: (a < 20)",
            ],
        ),
        (
            "explain with c as materialized (select a, b from k) select * from c x where x.a <> 1",
            [
                "CTE Scan on c x  (cost=15.00..37.50 rows=995 width=36)",
                "  Filter: (a <> 1)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        # A computed entry is evaluated once an output row (it printed
        # 35.00 with no WHERE, the entry not charged).
        (
            "explain with c as materialized (select a, b from k) select a + 1 from c",
            [
                "CTE Scan on c  (cost=15.00..37.50 rows=1000 width=4)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain with c as materialized (select a, b from k) select lower(b) from c "
            "where a = 1",
            [
                "CTE Scan on c  (cost=15.00..37.51 rows=5 width=32)",
                "  Filter: (a = 1)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        # The scan returns what the aggregates read, and filters first.
        (
            "explain with c as materialized (select a, b from k) select sum(a) from c",
            [
                "Aggregate  (cost=37.50..37.51 rows=1 width=8)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain with c as materialized (select a, b from k) select count(*), max(b) from c",
            [
                "Aggregate  (cost=40.00..40.01 rows=1 width=40)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=32)",
            ],
        ),
        (
            "explain with c as materialized (select a, b from k) select count(*) from c "
            "where a = 1",
            [
                "Aggregate  (cost=37.51..37.52 rows=1 width=8)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  CTE Scan on c  (cost=0.00..22.50 rows=5 width=0)",
                "        Filter: (a = 1)",
            ],
        ),
        (
            "explain with c as materialized (select a, b from k) select b from c order by b",
            [
                "Sort  (cost=84.83..87.33 rows=1000 width=32)",
                "  Sort Key: c.b",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=32)",
            ],
        ),
    ],
)
def test_a_cte_scan_under_a_filter_or_an_aggregate_is_priced(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The CTE Scan and the node over it printed zeros (RP-1735): a Filter
    is priced as `cost_ctescan` prices the quals, a CTE's outputs having
    no statistics, and a Sort or a plain Aggregate over the scan from its
    estimate."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2050")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain with c as materialized (select a, b from k) select a from c where a = 1 "
            "order by a",
            [
                "CTE Scan on c  (cost=15.00..37.50 rows=5 width=4)",
                "  Filter: (a = 1)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            ],
        ),
        (
            "explain with c as materialized (select a, b from k) select a, b from c "
            "where b = 'x' order by b, a",
            [
                "Sort  (cost=37.56..37.57 rows=5 width=36)",
                "  Sort Key: c.a",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  CTE Scan on c  (cost=0.00..22.50 rows=5 width=36)",
                "        Filter: (b = 'x'::text)",
            ],
        ),
        (
            "explain with c as materialized (select a, b from k) select a from c where a = 1 "
            "order by a limit 1",
            [
                "Limit  (cost=15.00..19.50 rows=1 width=4)",
                "  CTE c",
                "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
                "  ->  CTE Scan on c  (cost=0.00..22.50 rows=5 width=4)",
                "        Filter: (a = 1)",
            ],
        ),
    ],
)
def test_a_where_constant_fixing_a_cte_scans_order_by_key_drops_it(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The Sort is drawn by every key written (RP-2050)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2051")
def test_a_sort_over_a_cte_scan_keys_a_computed_output_by_its_expression(rust_pg: Any) -> None:
    """The Sort Key printed the column the cast reads, `c.a` (RP-2051)."""
    query = (
        "explain (costs off) with c as materialized (select a, b from k) "
        "select a::text from c order by a"
    )
    assert _plan(rust_pg, query) == [
        "Sort",
        "  Sort Key: ((c.a)::text)",
        "  CTE c",
        "    ->  Seq Scan on k",
        "  ->  CTE Scan on c",
    ]


@pytest.mark.backlog_fixed("RP-1736")
def test_a_cte_reading_another_cte_is_priced(rust_pg: Any) -> None:
    """The second CTE's plan and its scan printed zeros (RP-1736)."""
    query = (
        "explain with c as materialized (select a from k), d as materialized "
        "(select a from c) select * from d"
    )
    assert _plan(rust_pg, query) == [
        "CTE Scan on d  (cost=35.00..55.00 rows=1000 width=4)",
        "  CTE c",
        "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        "  CTE d",
        "    ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=4)",
    ]


@pytest.mark.backlog_fixed("RP-1736")
def test_a_with_inside_a_cte_is_drawn_under_its_plan(rust_pg: Any) -> None:
    """The inner WITH's `CTE d` was drawn beside `CTE c`, under the top
    node, and every cost above `d`'s Seq Scan was zero (RP-1736)."""
    query = (
        "explain with c as materialized (with d as materialized (select a from k) "
        "select a from d) select * from c"
    )
    assert _plan(rust_pg, query) == [
        "CTE Scan on c  (cost=35.00..55.00 rows=1000 width=4)",
        "  CTE c",
        "    ->  CTE Scan on d  (cost=15.00..35.00 rows=1000 width=4)",
        "          CTE d",
        "            ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
    ]


@pytest.mark.backlog_fixed("RP-1736")
def test_a_chain_of_ctes_charges_each_plan_once(rust_pg: Any) -> None:
    """Three CTEs, each reading the one before: each plan pays for none of
    the CTEs it reads, and the top node for all three (RP-1736)."""
    query = (
        "explain with b as materialized (select a from k), c as materialized "
        "(select a from b), d as materialized (select a from c) select * from d"
    )
    assert _plan(rust_pg, query) == [
        "CTE Scan on d  (cost=55.00..75.00 rows=1000 width=4)",
        "  CTE b",
        "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        "  CTE c",
        "    ->  CTE Scan on b  (cost=0.00..20.00 rows=1000 width=4)",
        "  CTE d",
        "    ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=4)",
    ]


@pytest.mark.backlog("RP-2052")
def test_a_cross_join_of_cte_scans_is_priced(rust_pg: Any) -> None:
    """The Nested Loop and both CTE Scans print zeros (RP-2052)."""
    query = (
        "explain with c as materialized (select a from k), d as materialized "
        "(select b from e) select * from c, d"
    )
    assert _plan(rust_pg, query) == [
        "Nested Loop  (cost=30.00..20060.00 rows=1000000 width=36)",
        "  CTE c",
        "    ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        "  CTE d",
        "    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
        "  ->  CTE Scan on c  (cost=0.00..20.00 rows=1000 width=4)",
        "  ->  CTE Scan on d  (cost=0.00..20.00 rows=1000 width=32)",
    ]


@pytest.mark.backlog("RP-1737")
def test_a_cte_bodys_relation_is_numbered_after_the_querys(rust_pg: Any) -> None:
    """The CTE's `k` prints with no alias (RP-1737)."""
    query = (
        "explain (costs off) with c as materialized (select a, b from k) select c.b, k.b "
        "from c join k on c.a = k.a"
    )
    assert _plan(rust_pg, query) == [
        "Hash Join",
        "  Hash Cond: (c.a = k.a)",
        "  CTE c",
        "    ->  Seq Scan on k k_1",
        "  ->  CTE Scan on c",
        "  ->  Hash",
        "        ->  Seq Scan on k",
    ]


@pytest.mark.backlog("RP-1738")
def test_a_merge_join_of_cte_scans_returns_rows_in_key_order(rust_pg: Any) -> None:
    """The rows come back in the CTE's order, 10, 20, 30 (RP-1738)."""
    query = (
        "with c as materialized (select a, b from k order by b, a) select x.a from c x, c y "
        "where x.a = y.a"
    )
    assert _rows(rust_pg, query)[:5] == [(1,), (2,), (3,), (4,), (5,)]


@pytest.mark.backlog_fixed("RP-1331")
def test_a_sort_over_a_cte_scan_qualifies_its_key(rust_pg: Any) -> None:
    """The Sort Key printed `a` (RP-1331)."""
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


@pytest.mark.backlog_fixed("RP-1331")
def test_a_sort_in_a_cte_qualifies_its_key(rust_pg: Any) -> None:
    """The CTE's own Sort printed `Sort Key: b, a` (RP-1331)."""
    query = (
        "explain (costs off) with c as materialized (select a, b from k order by b, a) "
        "select a from c"
    )
    assert _plan(rust_pg, query) == [
        "CTE Scan on c",
        "  CTE c",
        "    ->  Sort",
        "          Sort Key: k.b, k.a",
        "          ->  Seq Scan on k",
    ]


@pytest.mark.backlog_fixed("RP-1331")
def test_an_on_conjunct_over_a_cte_alone_filters_its_scan(rust_pg: Any) -> None:
    """The nullable side's conjunct was printed nowhere (RP-1331)."""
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


@pytest.mark.backlog_fixed("RP-1331")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        # A body with no relation: the CTE's own entry and its subquery's
        # are two.
        (
            "with c as materialized (select 1 as a) select * from c order by a",
            ["Sort", "  Sort Key: c.a", "  CTE c", "    ->  Result", "  ->  CTE Scan on c"],
        ),
        # By the reference's alias, each key's direction after it.
        (
            "with c as materialized (select * from k) select * from c x order by a desc, b",
            [
                "Sort",
                "  Sort Key: x.a DESC, x.b",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  ->  CTE Scan on c x",
            ],
        ),
        # A computed key (it printed `__order0`).
        (
            "with c as materialized (select * from k) select * from c order by a + 1",
            [
                "Sort",
                "  Sort Key: ((c.a + 1))",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  ->  CTE Scan on c",
            ],
        ),
        # A key by its output name is the column it reads (it printed `z`).
        (
            "with c as materialized (select * from k) select a as z from c order by z",
            [
                "Sort",
                "  Sort Key: c.a",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  ->  CTE Scan on c",
            ],
        ),
        # In the body: a computed key, and one by the table's alias.
        (
            "with c as materialized (select a, b from k order by a + 1) select a from c",
            [
                "CTE Scan on c",
                "  CTE c",
                "    ->  Sort",
                "          Sort Key: ((k.a + 1))",
                "          ->  Seq Scan on k",
            ],
        ),
        (
            "with c as materialized (select a, b from k kk order by b desc nulls last) "
            "select a from c",
            [
                "CTE Scan on c",
                "  CTE c",
                "    ->  Sort",
                "          Sort Key: kk.b DESC NULLS LAST",
                "          ->  Seq Scan on k kk",
            ],
        ),
        # A Group Key in the body and one over the scan, a Sort above each.
        (
            "with c as materialized (select b, count(*) n from k group by b) "
            "select * from c order by n",
            [
                "Sort",
                "  Sort Key: c.n",
                "  CTE c",
                "    ->  HashAggregate",
                "          Group Key: k.b",
                "          ->  Seq Scan on k",
                "  ->  CTE Scan on c",
            ],
        ),
        (
            "with c as materialized (select * from k) select b, count(*) from c group by b",
            [
                "HashAggregate",
                "  Group Key: c.b",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  ->  CTE Scan on c",
            ],
        ),
        # A window's Sort.
        (
            "with c as materialized (select * from k) "
            "select a, row_number() over (order by b) from c",
            [
                "WindowAgg",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  ->  Sort",
                "        Sort Key: c.b",
                "        ->  CTE Scan on c",
            ],
        ),
        # A CTE over another, each with a Sort.
        (
            "with c as materialized (select * from k), "
            "d as materialized (select * from c order by b) select * from d order by a",
            [
                "Sort",
                "  Sort Key: d.a",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  CTE d",
                "    ->  Sort",
                "          Sort Key: c.b",
                "          ->  CTE Scan on c",
                "  ->  CTE Scan on d",
            ],
        ),
    ],
)
def test_a_plan_with_a_cte_qualifies_its_sort_and_group_keys(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each key printed bare, or as the executor's own name for it (RP-1331)."""
    assert _plan(rust_pg, "explain (costs off) " + query) == expected


@pytest.mark.backlog_fixed("RP-1331")
@pytest.mark.parametrize(
    ("query", "scan"),
    [
        # Two conjuncts, in the order written.
        (
            "select e.b from e left join c x on x.a = e.a and x.a > 0 and x.a < 5",
            ["CTE Scan on c x", "Filter: ((a > 0) AND (a < 5))"],
        ),
        # Under the CTE's own name.
        (
            "select e.b from e left join c on c.a = e.a and c.a > 0",
            ["CTE Scan on c", "Filter: (a > 0)"],
        ),
        # A RIGHT join's nullable side is its left.
        (
            "select e.b from c x right join e on x.a = e.a and x.a > 0",
            ["CTE Scan on c x", "Filter: (a > 0)"],
        ),
    ],
)
def test_each_nullable_side_conjunct_over_a_cte_filters_its_scan(
    query: str, scan: list[str], rust_pg: Any
) -> None:
    """None of them was printed (RP-1331)."""
    cte = "explain (costs off) with c as materialized (select 1 as a) "
    join = "c.a" if scan[0] == "CTE Scan on c" else "x.a"
    assert _plan(rust_pg, cte + query) == [
        "Hash Left Join",
        f"  Hash Cond: (e.a = {join})",
        "  CTE c",
        "    ->  Result",
        "  ->  Seq Scan on e",
        "  ->  Hash",
        f"        ->  {scan[0]}",
        f"              {scan[1]}",
    ]


@pytest.mark.backlog_fixed("RP-1332")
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
    """The FROM-less one was 0A000; the other printed no InitPlan (RP-1332)."""
    assert _plan(rust_pg, query) == expected
