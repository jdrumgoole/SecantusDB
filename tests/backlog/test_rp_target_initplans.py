"""A scalar subquery in the select list is an InitPlan (RP-1332), and what
EXPLAIN still gets wrong around one: the shapes it does not draw, and the
plans of a select list with a constant where the InitPlan's output is.

`SS_process_sublinks` makes an InitPlan of every uncorrelated EXPR sublink,
the target list's first (`subquery_planner` preprocesses it before any
qual), and `SS_attach_initplans` hangs them on the top plan node, which
`SS_charge_for_initplans` charges for them.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan, _rows


@pytest.mark.backlog_fixed("RP-1332")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a, (select 1), (select 'x'::text) from e",
            [
                "Seq Scan on e  (cost=0.02..15.02 rows=1000 width=40)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            ],
        ),
        (
            "explain select (select 1) as x, a from e where b = (select 'v3'::text)",
            [
                "Seq Scan on e  (cost=0.02..17.52 rows=100 width=8)",
                "  Filter: (b = $1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            ],
        ),
        (
            "explain select a + (select 1) from e",
            [
                "Seq Scan on e  (cost=0.01..17.51 rows=1000 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a, (select 1) from e order by b",
            [
                "Sort  (cost=64.84..67.34 rows=1000 width=11)",
                "  Sort Key: e.b",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=11)",
            ],
        ),
        (
            "explain with c as materialized (select 1 as a) select a, (select 2) from c",
            [
                "CTE Scan on c  (cost=0.02..0.04 rows=1 width=8)",
                "  CTE c",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain (costs off) select (select 1) union all select 2",
            [
                "Append",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Result",
                "  ->  Result",
            ],
        ),
        (
            "explain select x.a, (select 1) from (select a from e) x",
            [
                "Seq Scan on e  (cost=0.01..15.01 rows=1000 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain (costs off) select case when a > 1 then (select 1) else (select 2) end from e",
            [
                "Seq Scan on e",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  InitPlan 2 (returns $1)",
                "    ->  Result",
            ],
        ),
    ],
)
def test_a_select_list_initplan_is_numbered_and_charged(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """None of these drew the select list's InitPlan: numbered ahead of the
    WHERE's and after a CTE's, charged to the top node, its output read by
    an operator for every row, and drawn through a pulled-up subquery and a
    UNION ALL's arm (RP-1332)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1742")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (analyze, costs off, timing off, summary off) select (select 1)",
            [
                "Result (actual rows=1 loops=1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a, (select 1) from e where a < 3",
            [
                "Seq Scan on e (actual rows=2 loops=1)",
                "  Filter: (a < 3)",
                "  Rows Removed by Filter: 998",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a + (select 1) from e where a < 3",
            [
                "Seq Scan on e (actual rows=2 loops=1)",
                "  Filter: (a < 3)",
                "  Rows Removed by Filter: 998",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select (select 1), (select 2) from e where a < 2",
            [
                "Seq Scan on e (actual rows=1 loops=1)",
                "  Filter: (a < 2)",
                "  Rows Removed by Filter: 999",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        # No row computed the select list: the InitPlan never ran.
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a, (select 1) from e where a < 0",
            [
                "Seq Scan on e (actual rows=0 loops=1)",
                "  Filter: (a < 0)",
                "  Rows Removed by Filter: 1000",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (never executed)",
            ],
        ),
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a, (select 1) from e where a < 3 limit 0",
            [
                "Limit (actual rows=0 loops=1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (never executed)",
                "  ->  Seq Scan on e (never executed)",
                "        Filter: (a < 3)",
            ],
        ),
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a, (select 1) from e limit 2",
            [
                "Limit (actual rows=2 loops=1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
                "  ->  Seq Scan on e (actual rows=2 loops=1)",
            ],
        ),
        # The rows an OFFSET skips were computed.
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a, (select 1) from e offset 2000",
            [
                "Limit (actual rows=0 loops=1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
                "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            ],
        ),
        # The statement runs with the subquery's value, not a stand-in.
        (
            "explain (analyze, costs off, timing off, summary off) select 1/(select 0) from e",
            ["ERROR 22012: division by zero"],
        ),
    ],
)
def test_analyze_draws_a_select_list_initplan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """The first two were 0A000 `SubLink is not supported yet` (RP-1742):
    under ANALYZE the statement ran as EXPLAIN planned it, its subqueries
    unresolved."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2059")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a from e where a = (select 1)",
            [
                "Seq Scan on e (actual rows=1 loops=1)",
                "  Filter: (a = $0)",
                "  Rows Removed by Filter: 999",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a from e where a < 0 and a = (select 1)",
            [
                "Seq Scan on e (actual rows=0 loops=1)",
                "  Filter: ((a < 0) AND (a = $0))",
                "  Rows Removed by Filter: 1000",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (never executed)",
            ],
        ),
        (
            "explain (analyze, costs off, timing off, summary off) "
            "select a, (select 1) as x from e where b = (select 'v3'::text) and a < 30",
            [
                "Seq Scan on e (actual rows=3 loops=1)",
                "  Filter: ((a < 30) AND (b = $1))",
                "  Rows Removed by Filter: 997",
                "  InitPlan 1 (returns $0)",
                "    ->  Result (actual rows=1 loops=1)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result (actual rows=1 loops=1)",
            ],
        ),
    ],
)
def test_analyze_draws_a_quals_initplan(query: str, expected: list[str], rust_pg: Any) -> None:
    """The first and third are 0A000 `SubLink is not supported yet`; the
    second prints the subquery in its Filter and no InitPlan (RP-2059)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1743")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select (select max(a) from e)",
            [
                "Result",
                "  InitPlan 1 (returns $0)",
                "    ->  Aggregate",
                "          ->  Seq Scan on e",
            ],
        ),
        (
            "explain (costs off) select (select (select 1))",
            [
                "Result",
                "  InitPlan 2 (returns $1)",
                "    ->  Result",
                "          InitPlan 1 (returns $0)",
                "            ->  Result",
            ],
        ),
        (
            "explain select (select max(a) from e)",
            [
                "Result  (cost=17.51..17.52 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Aggregate  (cost=17.50..17.51 rows=1 width=4)",
                "          ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select (select (select 1)), (select 2), a from e "
            "where b = (select 'v3'::text)",
            [
                "Seq Scan on e  (cost=0.04..17.54 rows=100 width=12)",
                "  Filter: (b = $3)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.01..0.02 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 4 (returns $3)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            ],
        ),
        (
            "explain select (select max(a) from e where a > (select 5)), a from e "
            "where b = (select 'v3'::text)",
            [
                "Seq Scan on e  (cost=18.36..35.86 rows=100 width=8)",
                "  Filter: (b = $2)",
                "  InitPlan 2 (returns $1)",
                "    ->  Aggregate  (cost=18.34..18.35 rows=1 width=4)",
                "          InitPlan 1 (returns $0)",
                "            ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "          ->  Seq Scan on e e_1  (cost=0.00..17.50 rows=333 width=4)",
                "                Filter: (a > $0)",
                "  InitPlan 3 (returns $2)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            ],
        ),
        (
            "explain select a, (select b from e order by b limit 1) from e",
            [
                "Seq Scan on e  (cost=20.00..35.00 rows=1000 width=36)",
                "  InitPlan 1 (returns $0)",
                "    ->  Limit  (cost=20.00..20.00 rows=1 width=3)",
                "          ->  Sort  (cost=20.00..22.50 rows=1000 width=3)",
                "                Sort Key: e_1.b",
                "                ->  Seq Scan on e e_1  (cost=0.00..15.00 rows=1000 width=3)",
            ],
        ),
        (
            "explain with c as materialized (select a from e) "
            "select (select max(a) from e), a from c",
            [
                "CTE Scan on c  (cost=32.51..52.51 rows=1000 width=8)",
                "  CTE c",
                "    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Aggregate  (cost=17.50..17.51 rows=1 width=4)",
                "          ->  Seq Scan on e e_1  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select (select count(*) from e), (select count(*) from e)",
            [
                "Result  (cost=35.02..35.03 rows=1 width=16)",
                "  InitPlan 1 (returns $0)",
                "    ->  Aggregate  (cost=17.50..17.51 rows=1 width=8)",
                "          ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=0)",
                "  InitPlan 2 (returns $1)",
                "    ->  Aggregate  (cost=17.50..17.51 rows=1 width=8)",
                "          ->  Seq Scan on e e_1  (cost=0.00..15.00 rows=1000 width=0)",
            ],
        ),
        (
            "explain (costs off) select (select 1 where false)",
            [
                "Result",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          One-Time Filter: false",
            ],
        ),
        (
            "explain select (select a from k where a = 3)",
            [
                "Result  (cost=8.29..8.30 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
                "          Index Cond: (a = 3)",
            ],
        ),
    ],
)
def test_a_select_list_initplan_reading_a_table_or_holding_one(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each was 0A000 `SubLink is not supported yet`: a select list's
    scalar subquery that reads a table, or holds a subquery of its own,
    drew no InitPlan. Its plan is priced as its own EXPLAIN's, its own
    InitPlans numbered first, and its relations named after the query's
    and the CTEs' (RP-1743)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-1743")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select (select 1) union select 2",
            [
                "Unique",
                "  ->  Sort",
                "        Sort Key: ($0)",
                "        ->  Append",
                "              ->  Result",
                "                    InitPlan 1 (returns $0)",
                "                      ->  Result",
                "              ->  Result",
            ],
        ),
        (
            "explain (costs off) values ((select 1))",
            ["Result", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        (
            "explain (costs off) insert into e select 1, (select 'x'::text)",
            ["Insert on e", "  InitPlan 1 (returns $0)", "    ->  Result", "  ->  Result"],
        ),
        (
            "explain (costs off) update e set b = (select 'x'::text)",
            ["Update on e", "  InitPlan 1 (returns $0)", "    ->  Result", "  ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) delete from e where a = (select 1)",
            [
                "Delete on e",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
                "        Filter: (a = $0)",
            ],
        ),
    ],
)
def test_an_initplan_of_another_shape_is_drawn(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """All but the DELETE are 0A000 `SubLink is not supported yet`; the DELETE
    prints the subquery in its Filter and no InitPlan (RP-1743). A subquery
    with a WHERE is not one `initplan::sub` recognises."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2060")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select (select max(a) from k where k.a = e.a) from e",
            [
                "Seq Scan on e",
                "  SubPlan 2",
                "    ->  Result",
                "          InitPlan 1 (returns $1)",
                "            ->  Limit",
                "                  ->  Index Only Scan using k_pkey on k",
                "                        Index Cond: ((a IS NOT NULL) AND (a = e.a))",
            ],
        ),
        (
            "explain (costs off) select a, (select b from k where k.a = e.a) from e",
            [
                "Seq Scan on e",
                "  SubPlan 1",
                "    ->  Index Scan using k_pkey on k",
                "          Index Cond: (a = e.a)",
            ],
        ),
    ],
)
def test_a_correlated_select_list_subquery_is_a_subplan(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each prints the bare `Seq Scan on e`, no SubPlan (RP-2060)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2061")
def test_an_order_by_a_scalar_subquery_is_an_initplan(rust_pg: Any) -> None:
    """The key is the InitPlan's parameter, a pseudoconstant whose pathkey
    is dropped, so nothing is sorted (RP-2061)."""
    assert _plan(rust_pg, "explain (costs off) select a from e order by (select 1)") == [
        "Seq Scan on e",
        "  InitPlan 1 (returns $0)",
        "    ->  Result",
    ]


@pytest.mark.backlog_fixed("RP-1744")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (verbose, costs off) select a, (select 1) from e",
            [
                "Seq Scan on public.e",
                "  Output: e.a, $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
            ],
        ),
        (
            "explain (verbose, costs off) select a from e where b = (select 'v3'::text)",
            [
                "Seq Scan on public.e",
                "  Output: e.a",
                "  Filter: (e.b = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 'v3'::text",
            ],
        ),
        ("explain (verbose, costs off) select 1", ["Result", "  Output: 1"]),
    ],
)
def test_verbose_over_an_initplan(query: str, expected: list[str], rust_pg: Any) -> None:
    """The columns were unprefixed and the InitPlan's `Result` had no
    Output; the FROM-less `Result` had none either (RP-1744)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1744")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (verbose, costs off) select 1+1 as two, now()",
            ["Result", "  Output: 2, now()"],
        ),
        (
            "explain (verbose, costs off) select 2::int8 + 1, 1.5 + 1, 2.0 * 3, 'a' || 'b'",
            ["Result", "  Output: '3'::bigint, 2.5, 6.0, 'ab'::text"],
        ),
        (
            "explain (verbose, costs off) select true and false, 1 is null, 1 < 2, not true",
            ["Result", "  Output: false, false, true, false"],
        ),
        (
            "explain (verbose, costs off) select null::int + 1, -(1), 7 / 2, 7 % 3",
            ["Result", "  Output: NULL::integer, '-1'::integer, 3, 1"],
        ),
        (
            "explain (verbose, costs off) select 'a' || null, 'a' || true, 'a' || 1.5::float8, "
            "'a' || 2.50, 'a' || '2020-01-01'::date",
            [
                "Result",
                "  Output: NULL::text, 'atrue'::text, 'a1.5'::text, 'a2.50'::text, "
                "('a'::text || ('2020-01-01'::date)::text)",
            ],
        ),
        (
            "explain (verbose, costs off) select random(), 'x', 'x'::varchar(3)",
            ["Result", "  Output: random(), 'x'::text, 'x'::character varying(3)"],
        ),
        (
            "explain (verbose, costs off) select 1 where false",
            ["Result", "  Output: 1", "  One-Time Filter: false"],
        ),
        (
            "explain (verbose, costs off) select (select 1)",
            [
                "Result",
                "  Output: $0",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
            ],
        ),
        (
            "explain (verbose, costs off) select a, (select 1) from e order by b",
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
            "explain (verbose, costs off) select a from e where b = (select 'v' || '3')",
            [
                "Seq Scan on public.e",
                "  Output: e.a",
                "  Filter: (e.b = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 'v3'::text",
            ],
        ),
    ],
)
def test_verbose_result_output(query: str, expected: list[str], rust_pg: Any) -> None:
    """A `Result`'s Output is its target list, an operator over constants
    folded to the Const it makes (`'a' || 1` too, which inlines to
    `textcat`; not over a date, whose output is stable), and the Vars
    beside an InitPlan prefixed (RP-1744)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2062")
def test_verbose_union_all_arms(rust_pg: Any) -> None:
    """Each FROM-less arm's `Result` prints no Output under the Append
    (RP-2062)."""
    assert _plan(rust_pg, "explain (verbose, costs off) select 1 union all select 2") == [
        "Append",
        "  ->  Result",
        "        Output: 1",
        "  ->  Result",
        "        Output: 2",
    ]


@pytest.mark.backlog_fixed("RP-2063")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain (costs off) select 1 limit 1", ["Limit", "  ->  Result"]),
        (
            "explain (verbose, costs off) select 1 limit 1",
            ["Limit", "  Output: 1", "  ->  Result", "        Output: 1"],
        ),
    ],
)
def test_a_from_less_limit(query: str, expected: list[str], rust_pg: Any) -> None:
    """The plan was the `Result` alone, with no `Limit` over it (RP-2063)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2064")
def test_verbose_function_scan(rust_pg: Any) -> None:
    """The scan was `Function Scan on generate_series`, with no schema, no
    Output and no Function Call (RP-2064)."""
    assert _plan(rust_pg, "explain (verbose, costs off) select 1 from generate_series(1,2)") == [
        "Function Scan on pg_catalog.generate_series",
        "  Output: 1",
        "  Function Call: generate_series(1, 2)",
    ]


@pytest.mark.backlog_fixed("RP-1745")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain (costs off) select count(*), 1 from e", ["Aggregate", "  ->  Seq Scan on e"]),
        (
            "explain (costs off) select 1 x from e group by a",
            ["HashAggregate", "  Group Key: a", "  ->  Seq Scan on e"],
        ),
    ],
)
def test_a_constant_beside_an_aggregate(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each printed `Subquery Scan on __grp` over the aggregate: the constant
    was split off the Agg's own target list (RP-1745)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1745")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("select count(*), 1, 'x', null from e", [(1000, 1, "x", None)]),
        ("select 1 x from e group by a order by a limit 3", [(1,), (1,), (1,)]),
        ("select count(*), 1 from e where false", [(0, 1)]),
        ("select a, 7, count(*) * 2 from e group by a order by a limit 2", [(1, 7, 2), (2, 7, 2)]),
    ],
)
def test_a_constant_beside_an_aggregate_answers(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """The constant, computed in the Agg's own target list per output row,
    answers as it did through the split (RP-1745)."""
    assert _rows(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1746")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select a, 1 from e where exists (select 1 from k where k.a = e.a)",
            [
                "Hash Join",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) select a, 1 from e where a in (select a from k)",
            [
                "Hash Join",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) select 1 from e where exists (select 1 from k where k.a = e.a)",
            [
                "Hash Join",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on k",
            ],
        ),
        # An expression over the outer side's columns, `b` named by both.
        (
            "explain (costs off) select e.a * 2, upper(b) from e where a in (select a from k)",
            [
                "Hash Join",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) select a, case when a > 1 then b end from e"
            " where a in (select a from k)",
            [
                "Hash Join",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on k",
            ],
        ),
        (
            "explain (costs off) select a, 1 from e where a in (select a from k where b = 'v2')",
            [
                "Hash Join",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on k",
                "              Filter: (b = 'v2'::text)",
            ],
        ),
        (
            "explain (costs off) select count(*) from e where a in (select a from k)",
            [
                "Aggregate",
                "  ->  Hash Join",
                "        Hash Cond: (e.a = k.a)",
                "        ->  Seq Scan on e",
                "        ->  Hash",
                "              ->  Seq Scan on k",
            ],
        ),
        # The select list's InitPlan stays on the join drawn.
        (
            "explain (costs off) select a, (select 1) from e where a in (select a from k)",
            [
                "Hash Join",
                "  Hash Cond: (e.a = k.a)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on k",
            ],
        ),
        (
            "explain select a, 1 from e where a in (select a from k)",
            [
                "Hash Join  (cost=27.50..45.14 rows=1000 width=8)",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
                "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        # A reference the written statement cannot resolve stays refused.
        (
            "explain (costs off) select a, k.b from e where a in (select a from k)",
            [
                'ERROR 42P01: missing FROM-clause entry for table "k"\n'
                "LINE 1: explain (costs off) select a, k.b from e where a in (select ...\n"
                "                                      ^",
            ],
        ),
    ],
)
def test_a_semi_join_beside_a_constant_target(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each printed `Seq Scan on e` with `Filter: (...)`: the inner join
    `reduce_unique_semijoins` makes was written only for a select list of
    the outer side's bare columns (RP-1746)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2070")
def test_an_initplan_survives_a_removed_join(rust_pg: Any) -> None:
    """The plan without the removed LEFT JOIN dropped the select list's
    InitPlan (RP-2070)."""
    assert _plan(rust_pg, "explain select e.a, (select 1) from e left join u on u.a = e.a") == [
        "Seq Scan on e  (cost=0.01..15.01 rows=1000 width=8)",
        "  InitPlan 1 (returns $0)",
        "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
    ]


@pytest.mark.backlog_fixed("RP-1747")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain (costs off) select a, 1 from e order by 2", ["Seq Scan on e"]),
        ("explain (costs off) select 1 as x from e order by x", ["Seq Scan on e"]),
        (
            "explain (costs off) select (select 1) as x from e order by x",
            ["Seq Scan on e", "  InitPlan 1 (returns $0)", "    ->  Result"],
        ),
        # Any pseudoconstant: a cast, an expression folded or not, a
        # stable call, and one written in the ORDER BY itself.
        ("explain (costs off) select a, 'q'::text as x from e order by x", ["Seq Scan on e"]),
        ("explain (costs off) select a, 1+1 as x from e order by x", ["Seq Scan on e"]),
        ("explain (costs off) select a, now() as x from e order by x", ["Seq Scan on e"]),
        ("explain (costs off) select a from e order by 1+1", ["Seq Scan on e"]),
        # Beside other keys the Sort is by those alone.
        (
            "explain (costs off) select a, 1 from e order by 2, a",
            ["Sort", "  Sort Key: a", "  ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) select a, 1 from e order by a, 2 desc",
            ["Sort", "  Sort Key: a", "  ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) select *, 1 as x from e order by x, a",
            ["Sort", "  Sort Key: a", "  ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) select a from e order by 1+1, a desc",
            ["Sort", "  Sort Key: a DESC", "  ->  Seq Scan on e"],
        ),
        (
            "explain (costs off) select a, (select 1) as x from e order by x, a",
            [
                "Sort",
                "  Sort Key: e.a",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
            ],
        ),
        # A volatile key is no constant: its Sort stays.
        (
            "explain (costs off) select a, random() as x from e order by x",
            ["Sort", "  Sort Key: (random())", "  ->  Seq Scan on e"],
        ),
    ],
)
def test_an_order_by_of_a_constant_sorts_nothing(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each printed a `Sort` on the constant over the scan (RP-1747)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1747")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("select a, 1 from e order by 2, a desc limit 3", [(1000, 1), (999, 1), (998, 1)]),
        ("select a from e order by 1+1, a desc limit 2", [(1000,), (999,)]),
        ("select a, 1 as x from e order by x desc, a limit 2 offset 1", [(2, 1), (3, 1)]),
    ],
)
def test_rows_ordered_beside_a_constant_key(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """The rows keep the other keys' order with the constant's dropped."""
    assert _rows(rust_pg, query) == expected


# A column the WHERE sets equal to an InitPlan's output (RP-440) is in an
# equivalence class with its Param, a pseudoconstant (`ec_has_const`), where
# the equality is of the column's operator family: its pathkey is redundant
# (`pathkey_is_redundant`), so the Sort is by the other keys, or gone, under
# a DISTINCT or a WITH TIES too, the column a resjunk entry of the scan
# still. An equality that casts the column (`a = (select 2.5)`) or an
# inequality leaves it.
@pytest.mark.backlog_fixed("RP-2094")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a from e where a = (select 1) order by a limit 2",
            [
                "Limit  (cost=0.01..17.51 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain select a, b from e where a = (select 1) order by a, b",
            [
                "Sort  (cost=17.52..17.53 rows=1 width=7)",
                "  Sort Key: e.b",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain select a, b from e where a = (select 1) order by a desc, b desc",
            [
                "Sort  (cost=17.52..17.53 rows=1 width=7)",
                "  Sort Key: e.b DESC",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain select a from e where a = (select 1) order by a",
            [
                "Seq Scan on e  (cost=0.01..17.51 rows=1 width=4)",
                "  Filter: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select b from e where a = (select 1) order by a",
            [
                "Seq Scan on e  (cost=0.01..17.51 rows=1 width=7)",
                "  Filter: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a from e x where x.a = (select 1) order by x.a",
            [
                "Seq Scan on e x  (cost=0.01..17.51 rows=1 width=4)",
                "  Filter: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a from e where (select 1) = a order by a desc nulls last",
            [
                "Seq Scan on e  (cost=0.01..17.51 rows=1 width=4)",
                "  Filter: ($0 = a)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a from e where a = (select 1::bigint) order by a",
            [
                "Seq Scan on e  (cost=0.01..17.51 rows=1 width=4)",
                "  Filter: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=8)",
            ],
        ),
        (
            "explain select a from e where a = (select 1::int2) order by a",
            [
                "Seq Scan on e  (cost=0.01..17.51 rows=1 width=4)",
                "  Filter: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=2)",
            ],
        ),
        (
            "explain select b from e where b = (select 'v3'::text) order by b",
            [
                "Seq Scan on e  (cost=0.01..17.51 rows=100 width=3)",
                "  Filter: (b = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            ],
        ),
        (
            "explain (costs off) select b from e where b = (select 'v3') order by b, a",
            [
                "Sort",
                "  Sort Key: e.a",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
                "        Filter: (b = $0)",
            ],
        ),
        (
            "explain select a from e where a = (select 2.5) order by a",
            [
                "Sort  (cost=20.07..20.08 rows=5 width=4)",
                "  Sort Key: e.a",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
                "  ->  Seq Scan on e  (cost=0.00..20.00 rows=5 width=4)",
                "        Filter: ((a)::numeric = $0)",
            ],
        ),
        (
            "explain select a from e where a = (select 1) and b = 'v1' order by a, b",
            [
                "Seq Scan on e  (cost=0.01..20.01 rows=1 width=7)",
                "  Filter: ((a = $0) AND (b = 'v1'::text))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a, b from e where a = (select 1) order by b, a",
            [
                "Sort  (cost=17.52..17.53 rows=1 width=7)",
                "  Sort Key: e.b",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain select distinct a from e where a = (select 1) order by a",
            [
                "Result  (cost=0.01..17.51 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Unique  (cost=0.00..17.50 rows=1 width=4)",
                "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
                "              Filter: (a = $0)",
            ],
        ),
        (
            "explain select a from e where a = (select 1) order by a fetch first 2 rows with ties",
            [
                "Limit  (cost=0.01..17.51 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain select a from e where a = (select 1) order by a for update",
            [
                "LockRows  (cost=0.01..17.52 rows=1 width=10)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=10)",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain select a from e where a = (select 1) order by a limit 3 for update",
            [
                "Limit  (cost=0.01..17.52 rows=1 width=10)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  LockRows  (cost=0.00..17.51 rows=1 width=10)",
                "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=10)",
                "              Filter: (a = $0)",
            ],
        ),
        (
            "explain select a from e where a = (select 1) order by a offset 1",
            [
                "Limit  (cost=17.51..17.51 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain select a, b from e where a > (select 1) order by a",
            [
                "Sort  (cost=31.46..32.29 rows=333 width=7)",
                "  Sort Key: e.a",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=7)",
                "        Filter: (a > $0)",
            ],
        ),
        (
            "explain select a from h where a = (select 1) order by a",
            [
                "Seq Scan on h  (cost=0.01..0.01 rows=1 width=8)",
                "  Filter: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a from u where a = (select 2) order by a",
            [
                "Index Only Scan using u_a on u  (cost=0.29..8.30 rows=1 width=4)",
                "  Index Cond: (a = $0)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        (
            "explain select a, b from e where a = (select 1) order by a, b limit 3",
            [
                "Limit  (cost=17.52..17.53 rows=1 width=7)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Sort  (cost=17.51..17.52 rows=1 width=7)",
                "        Sort Key: e.b",
                "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
                "              Filter: (a = $0)",
            ],
        ),
        (
            "explain select a, (select 2) from e where a = (select 1) order by a",
            [
                "Seq Scan on e  (cost=0.02..17.52 rows=1 width=8)",
                "  Filter: (a = $1)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  InitPlan 2 (returns $1)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
    ],
)
def test_an_order_by_a_column_equated_with_an_initplan_sorts_nothing(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It printed a `Sort` by `e.a` under the Limit (RP-2094)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2094")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("select a, b from e where a = (select 7) order by a, b desc", [(7, "v7")]),
        ("select a, b from e where a = (select 7) order by a limit 2", [(7, "v7")]),
        ("select b from e where a = (select 7) order by a", [("v7",)]),
        ("select distinct a from e where a = (select 7) order by a", [(7,)]),
        ("select a from e where a = (select 7) order by a fetch first 1 rows with ties", [(7,)]),
        (
            "select a, b from e where b = (select 'v3'::text) order by b, a limit 3",
            [(3, "v3"), (13, "v3"), (23, "v3")],
        ),
    ],
)
def test_rows_ordered_beside_a_column_equated_with_an_initplan(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """The rows keep the other keys' order with the fixed column's dropped."""
    assert _rows(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1748")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain (costs off) select a from e for update", ["LockRows", "  ->  Seq Scan on e"]),
        # Below the Limit, over the Sort, the Limit priced over it.
        (
            "explain select a from e order by a limit 5 for update",
            [
                "Limit  (cost=31.61..31.67 rows=5 width=10)",
                "  ->  LockRows  (cost=31.61..44.11 rows=1000 width=10)",
                "        ->  Sort  (cost=31.61..34.11 rows=1000 width=10)",
                "              Sort Key: a",
                "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
        (
            "explain select a from e offset 10 for update",
            [
                "Limit  (cost=0.25..25.00 rows=990 width=10)",
                "  ->  LockRows  (cost=0.00..25.00 rows=1000 width=10)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
        # The `ctid` no index holds: an index scan, never index-only.
        (
            "explain select a from k where a = 3 for update",
            [
                "LockRows  (cost=0.28..8.30 rows=1 width=10)",
                "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=10)",
                "        Index Cond: (a = 3)",
            ],
        ),
        # Every relation's `ctid`, the one not locked too.
        (
            "explain select e.a from e join k on e.a = k.a for update of e",
            [
                "LockRows  (cost=27.50..55.14 rows=1000 width=16)",
                "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=16)",
                "        Hash Cond: (e.a = k.a)",
                "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=10)",
                "        ->  Hash  (cost=15.00..15.00 rows=1000 width=10)",
                "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=10)",
            ],
        ),
        # The InitPlan is the top node's, charged to it alone.
        (
            "explain select (select 1), a from e for update",
            [
                "LockRows  (cost=0.01..25.01 rows=1000 width=14)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=14)",
            ],
        ),
        (
            "explain (costs off) select a from e where a = (select 1) for update",
            [
                "LockRows",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "  ->  Seq Scan on e",
                "        Filter: (a = $0)",
            ],
        ),
        (
            "explain (verbose) select a, b from e order by a limit 3 for update",
            [
                "Limit  (cost=27.92..27.96 rows=3 width=13)",
                "  Output: a, b, ctid",
                "  ->  LockRows  (cost=27.92..40.42 rows=1000 width=13)",
                "        Output: a, b, ctid",
                "        ->  Sort  (cost=27.92..30.42 rows=1000 width=13)",
                "              Output: a, b, ctid",
                "              Sort Key: e.a",
                "              ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=13)",
                "                    Output: a, b, ctid",
            ],
        ),
        # No relation, no row mark: no LockRows.
        ("explain select 1 for update", ["Result  (cost=0.00..0.01 rows=1 width=4)"]),
    ],
)
def test_for_update_is_a_lockrows(query: str, expected: list[str], rust_pg: Any) -> None:
    """Each printed its plan with no LockRows, its widths without the
    `ctid` each relation's row mark reads, and `k`'s scan index-only
    (RP-1748)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1749")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select a, 1 from e union all select a, 2 from e",
            ["Append", "  ->  Seq Scan on e", "  ->  Seq Scan on e e_1"],
        ),
        (
            "explain (costs off) select a from e where a < 5"
            " union all select a from e where a > 990",
            [
                "Append",
                "  ->  Seq Scan on e",
                "        Filter: (a < 5)",
                "  ->  Seq Scan on e e_1",
                "        Filter: (a > 990)",
            ],
        ),
    ],
)
def test_a_union_alls_second_scan_is_numbered(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It printed `Seq Scan on e` for both arms (RP-1749)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1750")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        ("explain (costs off) select 1 from kv", ["Seq Scan on k"]),
        (
            "explain select 1 from kv",
            ["Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)"],
        ),
        (
            "explain select * from kv",
            ["Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)"],
        ),
        (
            "explain select * from kv k",
            ["Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)"],
        ),
        (
            "explain select 1 from kv where a = 3",
            [
                "Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
                "  Index Cond: (a = 3)",
            ],
        ),
        # A star over a column list, which is what a view is stored as
        # (`SELECT k.a, k.b FROM k`), pulls up too.
        (
            "explain select * from (select a, b from k) s",
            ["Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)"],
        ),
        (
            "explain select s.* from (select a as x, b from k) s",
            ["Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)"],
        ),
    ],
)
def test_a_view_read_for_a_constant_is_pulled_up(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It printed `Subquery Scan on kv` over the scan (RP-1750)."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-1751")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a, 1 from e limit 3",
            [
                "Limit  (cost=0.00..0.04 rows=3 width=8)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=8)",
            ],
        ),
        (
            "explain select a, 1 as x from e order by x limit 2",
            [
                "Limit  (cost=0.00..0.03 rows=2 width=8)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=8)",
            ],
        ),
        (
            "explain select distinct 1 from e",
            [
                "Unique  (cost=0.00..15.00 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select 1 from generate_series(1, 3)",
            ["Function Scan on generate_series  (cost=0.00..0.03 rows=3 width=4)"],
        ),
        (
            "explain select 1::int4 from e, k where e.a = k.a",
            [
                "Hash Join  (cost=27.50..45.14 rows=1000 width=4)",
                "  Hash Cond: (e.a = k.a)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
                "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        # A literal's cast is folded to a constant (`eval_const_expressions`).
        (
            "explain select a, 1::int8 from e limit 3",
            [
                "Limit  (cost=0.00..0.04 rows=3 width=12)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=12)",
            ],
        ),
        # Every DISTINCT pathkey redundant: a Unique of no columns, one row.
        (
            "explain select distinct 1, 'x'::text from e",
            [
                "Unique  (cost=0.00..15.00 rows=1 width=36)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=36)",
            ],
        ),
        (
            "explain select distinct 1 from e where a = 5",
            [
                "Unique  (cost=0.00..17.50 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
                "        Filter: (a = 5)",
            ],
        ),
        (
            "explain select 1::int4, generate_series from generate_series(1, 3)",
            ["Function Scan on generate_series  (cost=0.00..0.03 rows=3 width=8)"],
        ),
        # An InitPlan's output in the place of the constant.
        (
            "explain select a, (select 1) from e where a in (select a from k)",
            [
                "Hash Join  (cost=27.51..45.15 rows=1000 width=8)",
                "  Hash Cond: (e.a = k.a)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
                "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select a, (select 1) from e limit 3",
            [
                "Limit  (cost=0.01..0.06 rows=3 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=8)",
            ],
        ),
        (
            "explain select distinct (select 1) from e",
            [
                "Unique  (cost=0.01..15.01 rows=1 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            ],
        ),
        (
            "explain select (select 1) from generate_series(1, 3)",
            [
                "Function Scan on generate_series  (cost=0.01..0.04 rows=3 width=4)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            ],
        ),
        # Priced, the IN's join hashes the filtered side, as PostgreSQL does.
        (
            "explain select a, 'x'::text from e where b = 'v1' and a in (select a from k)",
            [
                "Hash Join  (cost=18.75..38.50 rows=100 width=36)",
                "  Hash Cond: (k.a = e.a)",
                "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
                "  ->  Hash  (cost=17.50..17.50 rows=100 width=4)",
                "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
                "              Filter: (b = 'v1'::text)",
            ],
        ),
        (
            "explain select a, 1 from k where a < 10 limit 3",
            [
                "Limit  (cost=0.28..2.99 rows=3 width=8)",
                "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.43 rows=9 width=8)",
                "        Index Cond: (a < 10)",
            ],
        ),
    ],
)
def test_a_plan_with_a_constant_target_is_priced(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each printed `cost=0.00..0.00 rows=0 width=0` on every node
    (RP-1751): the Limit, Unique, Function Scan and join pricers declined
    any computed select-list entry, and a literal's cast was not folded."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog_fixed("RP-2097")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select a, (select 1) + 1 from e limit 3",
            [
                "Limit  (cost=0.01..0.06 rows=3 width=8)",
                "  InitPlan 1 (returns $0)",
                "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
                "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1000 width=8)",
            ],
        ),
    ],
)
def test_an_operator_over_an_initplan_under_a_limit_is_priced(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It printed `cost=0.00..0.00 rows=0 width=0` on the Limit and its
    scan (RP-2097): the operator over the InitPlan's output is evaluated
    for every row the scan returns, one `cpu_operator_cost` each."""
    assert _plan(rust_pg, query) == expected


@pytest.mark.backlog("RP-2098")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select distinct a, 1 from e",
            [
                "HashAggregate  (cost=20.00..30.00 rows=1000 width=8)",
                "  Group Key: a, 1",
                "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=8)",
            ],
        ),
    ],
)
def test_a_distinct_of_a_column_and_a_constant_is_hashed(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """It prints an unpriced `Unique` straight over the scan, a plan
    PostgreSQL never makes (RP-2098)."""
    assert _plan(rust_pg, query) == expected
