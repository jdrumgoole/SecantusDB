"""RP-1521: a join of set-returning functions or VALUES lists ran in FROM
order, and what was found while fixing it (RP-1523 to RP-1528).

PostgreSQL sizes each item (a function by its support function or its
`prorows`, a VALUES list by its length) and nests them as its join search
finds cheapest, so with no ORDER BY the rows come out in that order. Every
answer here is PostgreSQL 15.20's (private cluster, 2026-11-30).
"""

from __future__ import annotations

from itertools import product
from typing import Any

import pytest

from tests.backlog.conftest import pg_answer


@pytest.mark.backlog_fixed("RP-1521")
def test_a_join_of_two_functions_puts_the_smaller_outermost(pg: Any) -> None:
    """PostgreSQL 15.20 (private cluster, 2026-11-30): a Nested Loop over
    `d` (2 rows) with `i` (3 rows) inner, so `d` changes slowest; this
    server nested them as written. Written with the smaller side first,
    both orders agree, which the second query pins."""
    got = pg_answer(pg, "select i, d from generate_series(1, 3) i, generate_series(1, 2) d")
    assert got == ("ok", [(1, 1), (2, 1), (3, 1), (1, 2), (2, 2), (3, 2)])
    got = pg_answer(pg, "select i, d from generate_series(1, 2) i, generate_series(1, 3) d")
    assert got == ("ok", [(1, 1), (1, 2), (1, 3), (2, 1), (2, 2), (2, 3)])


def _rows(order: str, **sides: list[Any]) -> list[tuple]:
    """The product of `sides`, in their order as columns, nested in
    `order` (outermost first)."""
    names = list(sides)
    out = []
    for combo in product(*(sides[n] for n in order)):
        row = dict(zip(order, combo, strict=True))
        out.append(tuple(row[n] for n in names))
    return out


_ONE_TO = {n: list(range(1, n + 1)) for n in (2, 3, 4)}

#: (id, query, its rows on PostgreSQL 15.20).
_ORDERS: list[tuple[str, str, list[tuple]]] = [
    (
        "cross join",
        "select a, b from generate_series(1,3) a cross join generate_series(1,2) b",
        _rows("ba", a=_ONE_TO[3], b=_ONE_TO[2]),
    ),
    (
        "join on true",
        "select a, b from generate_series(1,3) a join generate_series(1,2) b on true",
        _rows("ba", a=_ONE_TO[3], b=_ONE_TO[2]),
    ),
    (
        "values beside a function",
        "select a, b from (values (1),(2),(3)) a(a), generate_series(1,2) b",
        _rows("ba", a=_ONE_TO[3], b=_ONE_TO[2]),
    ),
    (
        # The VALUES list is materialised, so it stays the inner side.
        "a shorter values list is still inner",
        "select a, b from generate_series(1,3) a, (values (1),(2)) b(b)",
        _rows("ab", a=_ONE_TO[3], b=_ONE_TO[2]),
    ),
    (
        "the longer of two values lists is outermost",
        "select a, b from (values (1),(2)) a(a), (values (1),(2),(3)) b(b)",
        _rows("ba", a=_ONE_TO[2], b=_ONE_TO[3]),
    ),
    (
        "two values lists without column aliases",
        "select a.column1, b.column1 from (values (1),(2)) a, (values (1),(2),(3)) b",
        _rows("ba", a=_ONE_TO[2], b=_ONE_TO[3]),
    ),
    (
        "three functions",
        "select a, b, c from generate_series(1,3) a, generate_series(1,2) b,"
        " generate_series(1,4) c",
        _rows("cba", a=_ONE_TO[3], b=_ONE_TO[2], c=_ONE_TO[4]),
    ),
    (
        "three functions of one size",
        "select a, b, c from generate_series(1,2) a, generate_series(1,2) b,"
        " generate_series(1,2) c",
        _rows("cab", a=_ONE_TO[2], b=_ONE_TO[2], c=_ONE_TO[2]),
    ),
    (
        "a nested join",
        "select a, b, c from generate_series(1,3) a cross join"
        " (generate_series(1,2) b cross join generate_series(1,4) c)",
        _rows("cba", a=_ONE_TO[3], b=_ONE_TO[2], c=_ONE_TO[4]),
    ),
    (
        "four functions",
        "select a, b, c, d from generate_series(1,3) a, generate_series(1,2) b,"
        " generate_series(1,2) c, generate_series(1,4) d",
        _rows("dabc", a=_ONE_TO[3], b=_ONE_TO[2], c=_ONE_TO[2], d=_ONE_TO[4]),
    ),
    (
        "a constant array is as long as it is",
        "select a, b from generate_series(1,3) a, unnest('{1,2}'::int[]) b",
        _rows("ba", a=_ONE_TO[3], b=_ONE_TO[2]),
    ),
    (
        "prorows of a function with no support function",
        "select a, b from jsonb_array_elements_text('[1,2]') a, generate_series(1,3) b",
        _rows("ba", a=["1", "2"], b=_ONE_TO[3]),
    ),
    (
        # An InitPlan's value is unknown to the planner: 1000 rows.
        "a subquery's value is not a constant",
        "select a, b from generate_series(1,(select 2)) a, generate_series(1,3) b",
        _rows("ba", a=_ONE_TO[2], b=_ONE_TO[3]),
    ),
    (
        "with ordinality",
        "select a, b from generate_series(1,3) with ordinality a(a, n), generate_series(1,2) b",
        _rows("ba", a=_ONE_TO[3], b=_ONE_TO[2]),
    ),
    (
        "rows from is as long as its longest",
        "select a, b from rows from (generate_series(1,3), generate_series(1,2)) r(a, x),"
        " generate_series(1,2) b",
        _rows("ba", a=_ONE_TO[3], b=_ONE_TO[2]),
    ),
    (
        "a one-row values list is pulled up",
        "select a, b, c from generate_series(1,3) a, generate_series(1,2) b, (values (9)) c(c)",
        _rows("bac", a=_ONE_TO[3], b=_ONE_TO[2], c=[9]),
    ),
    (
        "a limit",
        "select a, b from generate_series(1,30) a, generate_series(1,20) b limit 3",
        [(1, 1), (2, 1), (3, 1)],
    ),
    (
        "an aggregate reads that order",
        "select array_agg(a * 10 + b) from generate_series(1,3) a, generate_series(1,2) b",
        [([11, 21, 31, 12, 22, 32],)],
    ),
]


@pytest.mark.backlog_fixed("RP-1521")
@pytest.mark.parametrize(
    ("sql", "rows"), [(q, r) for _, q, r in _ORDERS], ids=[i for i, _, _ in _ORDERS]
)
def test_a_join_of_functions_is_in_the_plans_order(pg: Any, sql: str, rows: list[tuple]) -> None:
    """Each query's rows as PostgreSQL 15.20's plan returns them."""
    assert pg_answer(pg, sql) == ("ok", rows)


@pytest.mark.backlog_fixed("RP-1521")
def test_a_bound_parameter_sizes_a_function_and_an_outer_row_does_not(pg: Any) -> None:
    """PostgreSQL's custom plan reads `$1` (2 rows here, then 5, against
    3); an outer row's value is an executor parameter, so the function over
    it is sized at 1000 rows and is the inner side."""
    sql = "select a, b from generate_series(1, %s::int) a, generate_series(1, 3) b"
    assert pg.execute(sql, (2,)).fetchall() == _rows("ab", a=[1, 2], b=[1, 2, 3])
    assert pg.execute(sql, (5,)).fetchall() == _rows("ba", a=[1, 2, 3, 4, 5], b=[1, 2, 3])
    pg.execute("create table rp1521_outer (x int)")
    pg.execute("insert into rp1521_outer values (2)")
    got = pg_answer(
        pg,
        "select array(select a * 10 + b from generate_series(1, o.x) a,"
        " generate_series(1, 2) b) from rp1521_outer o",
    )
    assert got == ("ok", [([11, 21, 12, 22],)])


@pytest.mark.backlog_fixed("RP-1521")
def test_an_insert_stores_the_plans_order(pg: Any) -> None:
    """`INSERT ... SELECT` stored the rows in FROM order."""
    pg.execute("create table rp1521_into (a int, b int)")
    pg.execute(
        "insert into rp1521_into select a, b from generate_series(1,3) a, generate_series(1,2) b"
    )
    got = pg_answer(pg, "select a, b from rp1521_into")
    assert got == ("ok", _rows("ba", a=[1, 2, 3], b=[1, 2]))


@pytest.mark.backlog_fixed("RP-1523")
def test_a_two_table_join_reads_a_sides_column_aliases(pg: Any) -> None:
    """A join of two items, one a subquery with column aliases, read its
    columns by the names they had inside: `v.x` below was NULL in every
    row, and a name only the aliases give was 42703."""
    pg.execute("create table rp1523 (k int)")
    pg.execute("insert into rp1523 values (1), (2)")
    got = pg_answer(pg, "select v.x from (select 1 as x, 2 as y) v(y, x), rp1523 w")
    assert got == ("ok", [(2,), (2,)])
    got = pg_answer(pg, "select k, y from rp1523, (select 2) v(y)")
    assert got == ("ok", [(1, 2), (2, 2)])
    got = pg_answer(pg, "select x, y from (values (1),(2)) v(x) cross join (values (4),(5)) w(y)")
    assert got == ("ok", [(1, 4), (1, 5), (2, 4), (2, 5)])


@pytest.mark.backlog_fixed("RP-1524")
def test_distinct_on_names_an_output_column(pg: Any) -> None:
    """`findTargetlistEntrySQL92`: a DISTINCT ON name now finds an output
    column's name first, and a name two outputs have was made 42702."""
    got = pg_answer(pg, "select distinct on (y) x as y from (values (1),(2)) t(x)")
    assert got == ("ok", [(1,), (2,)])
    got = pg_answer(
        pg,
        "select distinct on (i) i, d from generate_series(1,3) i, generate_series(1,2) d"
        " order by i, d",
    )
    assert got == ("ok", [(1, 1), (2, 1), (3, 1)])
    got = pg_answer(
        pg,
        "select distinct on (a) b as a, a as b from (values (1,5),(2,5),(3,6)) v(a,b)"
        " order by a, b",
    )
    assert got == ("ok", [(5, 1), (6, 3)])
    got = pg_answer(pg, "select distinct on (q) x as q, y as q from (values (1, 2)) t(x, y)")
    assert got == ("err", "42702", 'DISTINCT ON "q" is ambiguous')


@pytest.mark.backlog("RP-1525")
def test_a_table_beside_a_function_is_searched(pg: Any) -> None:
    """A never-analysed table is estimated at 2550 rows, so the function
    is the outer side of a Nested Loop over a Materialize of it."""
    pg.execute("create table rp1525 (x int)")
    pg.execute("insert into rp1525 values (1), (2)")
    got = pg_answer(pg, "select i, x from rp1525, generate_series(1,3) i")
    assert got == ("ok", [(1, 1), (1, 2), (2, 1), (2, 2), (3, 1), (3, 2)])


@pytest.mark.backlog("RP-1526")
def test_a_filtered_join_of_functions_is_searched(pg: Any) -> None:
    """A join filter leaves the smaller function outermost."""
    got = pg_answer(
        pg, "select i, d from generate_series(1,3) i, generate_series(1,2) d where i <> d"
    )
    assert got == ("ok", [(2, 1), (3, 1), (1, 2), (3, 2)])


@pytest.mark.backlog("RP-1526")
def test_a_lateral_function_is_searched(pg: Any) -> None:
    """`c` and `a` are joined first, `c` outermost, and `b` is run for
    each of their rows under a Memoize."""
    got = pg_answer(
        pg,
        "select a, b, c from generate_series(1,3) a, generate_series(1,a) b,"
        " generate_series(1,2) c",
    )
    assert got == (
        "ok",
        [(a, b, c) for c in (1, 2) for a in (1, 2, 3) for b in range(1, a + 1)],
    )


@pytest.mark.backlog("RP-1526")
def test_a_union_beside_a_function_is_searched(pg: Any) -> None:
    """The Append of three Results is materialised as the inner side."""
    got = pg_answer(
        pg,
        "select x, d from (select 3 union all select 4 union all select 5) s(x),"
        " generate_series(1,2) d",
    )
    assert got == ("ok", [(3, 1), (4, 1), (5, 1), (3, 2), (4, 2), (5, 2)])


@pytest.mark.backlog("RP-1527")
def test_explain_prices_a_join_of_functions(pg: Any) -> None:
    """`cost_functionscan` and `cost_nestloop`, and each scan's alias."""
    got = pg_answer(pg, "explain select i, d from generate_series(1,3) i, generate_series(1,2) d")
    assert got == (
        "ok",
        [
            ("Nested Loop  (cost=0.01..0.15 rows=6 width=8)",),
            ("  ->  Function Scan on generate_series d  (cost=0.00..0.02 rows=2 width=4)",),
            ("  ->  Function Scan on generate_series i  (cost=0.00..0.03 rows=3 width=4)",),
        ],
    )


@pytest.mark.backlog_fixed("RP-1528")
def test_a_from_functions_arguments_are_resolved_first(pg: Any) -> None:
    """`ParseFuncOrColumn` was given arguments already transformed: an
    unknown column in them was 42703 before the unknown function."""
    got = pg_answer(pg, "select 1 from no_such_fn(y)")
    assert got == ("err", "42703", 'column "y" does not exist')
