"""Regression tests of which rows, and which of their values, an aggregate
reads: the outer WHERE over a joined subquery (RP-1484) and FILTER before
the arguments (RP-1485). Both were found working RP-1227. Every answer is
PostgreSQL 15.20's."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import pg_answer

_JOINED = "(select n.nspname as x from pg_class c join pg_namespace n on c.relnamespace = n.oid) s"
_V = "(values (0, 1), (2, 1), (5, 2)) v(a, g)"


@pytest.mark.backlog_fixed("RP-1484")
@pytest.mark.parametrize(
    ("sql", "rows"),
    [
        (f"select count(*) from {_JOINED} where x = 'no such schema'", [(0,)]),
        (f"select count(*) from {_JOINED} where x = 'pg_catalog' and false", [(0,)]),
        (
            f"select x, count(*) > 0 from {_JOINED} where x = 'no such schema' group by x",
            [],
        ),
        (
            f"select count(*) from {_JOINED} where x = 'no such schema' having count(*) > 0",
            [],
        ),
        (
            f"select x, count(*) > 0 from {_JOINED} where x = 'pg_catalog' group by x",
            [("pg_catalog", True)],
        ),
        (f"select array_agg(x) from {_JOINED} where x = 'no such schema'", [(None,)]),
    ],
)
def test_an_outer_where_over_a_joined_subquery_is_applied(pg: Any, sql: str, rows: list) -> None:
    """An aggregate over a subquery that is a two-table join dropped the
    outer query's WHERE and aggregated every joined row (410 for 0)."""
    assert pg_answer(pg, sql) == ("ok", rows)


@pytest.mark.backlog_fixed("RP-1484")
def test_an_outer_where_over_a_joined_subquery_of_tables_is_applied(pg: Any) -> None:
    """The same over stored tables, whose join is streamed."""
    pg.execute("create table rp1484_a (a int, b int)")
    pg.execute("create table rp1484_b (b int)")
    try:
        pg.execute("insert into rp1484_a select g, g % 2 from generate_series(1, 10) g")
        pg.execute("insert into rp1484_b values (0), (1)")
        joined = "(select a.a as x from rp1484_a a join rp1484_b b on a.b = b.b) s"
        assert pg_answer(pg, f"select count(*), sum(x) from {joined} where x <= 4") == (
            "ok",
            [(4, 10)],
        )
        assert pg_answer(
            pg, f"select x % 2, count(*) from {joined} where x > 7 group by 1 order by 1"
        ) == ("ok", [(0, 2), (1, 1)])
    finally:
        pg.execute("drop table rp1484_a, rp1484_b")


@pytest.mark.backlog_fixed("RP-1485")
@pytest.mark.parametrize(
    ("sql", "rows"),
    [
        (f"select sum(10 / a) filter (where a <> 0) from {_V}", [(7,)]),
        (
            f"select g, sum(10 / a) filter (where a <> 0) from {_V} group by g order by g",
            [(1, 5), (2, 2)],
        ),
        (f"select array_agg(10 / a) filter (where a <> 0) from {_V}", [([5, 2],)]),
        (
            f"select g, max(10 / a) filter (where a <> 0) from {_V} group by rollup (g) order by g",
            [(1, 5), (2, 2), (None, 5)],
        ),
        (
            f"select stddev(10 / a) filter (where a <> 0) ::text from {_V}",
            [("2.1213203435596426",)],
        ),
        (f"select sum(a) filter (where (select a > 1)) from {_V}", [(7,)]),
        (
            f"select a, sum(10 / a) filter (where a <> 0) over () from {_V} order by a",
            [(0, 7), (2, 7), (5, 7)],
        ),
        (
            f"select a, array_agg(10 / a) filter (where a <> 0) over (order by a) from {_V} "
            "order by a",
            [(0, None), (2, [5]), (5, [5, 2])],
        ),
    ],
)
def test_a_filter_is_tested_before_the_arguments(pg: Any, sql: str, rows: list) -> None:
    """An aggregate's argument was evaluated for every row, so one its
    FILTER drops could still raise: 22012 where PostgreSQL answers."""
    assert pg_answer(pg, sql) == ("ok", rows)


@pytest.mark.backlog_fixed("RP-1485")
@pytest.mark.parametrize(
    "sql",
    [
        f"select sum(10 / a) from {_V}",
        f"select count(*) filter (where 10 / a > 1) from {_V}",
        f"select a, max(10 / a) over () from {_V}",
    ],
)
def test_a_kept_rows_argument_still_raises(pg: Any, sql: str) -> None:
    """Without a FILTER, or inside one, the division is still evaluated."""
    assert pg_answer(pg, sql)[:2] == ("err", "22012")
