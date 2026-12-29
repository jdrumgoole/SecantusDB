"""RP-1352 (a view over a subscripted `ARRAY[...]` could not be created;
fixed) beyond its own gap test: every kind of expression whose parentheses
the deparser dropped before a subscript or a field, the divergences in
`pg_get_viewdef`'s subscripts fixed with it, and the gaps found beside them.

The expected answers were measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster on 2026-12-01.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_SETUP = [
    "drop table if exists t1352 cascade",
    "drop function if exists fi1352(int)",
    "drop type if exists ct1352",
    "create type ct1352 as (a int, b int[])",
    "create table t1352 (k int, s smallint, txt text, v varchar(5), arr int[], j jsonb, c ct1352)",
    "insert into t1352 values (1, 1, 'a', 'a', '{10,20,30}', '{\"a\": [1, 2]}', row(5, '{6,7}'))",
    "create function fi1352(int) returns int language sql as 'select $1'",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    dsn = _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
    yield dsn
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _SETUP[:3]:
            c.execute(q)


def _ask(c: psycopg.Connection[Any], sql: str) -> Any:
    """The rows of `sql` (`None` without any), or its error."""
    try:
        cur = c.execute(sql)
        return cur.fetchall() if cur.description else None
    except psycopg.Error as e:
        return (e.sqlstate, e.diag.message_primary)


def _view(dsn: str, query: str) -> tuple[Any, Any, Any]:
    """A view over `query`: its creation, its rows and `pg_get_viewdef`."""
    with psycopg.connect(dsn, autocommit=True, prepare_threshold=None) as c:
        c.execute("drop view if exists v1352")
        got = (
            _ask(c, f"create view v1352 as {query}"),
            _ask(c, "select * from v1352"),
            _ask(c, "select pg_get_viewdef('v1352'::regclass)"),
        )
        c.execute("drop view if exists v1352")
    return got


def _printed(text: str) -> list[tuple[str]]:
    return [(f" SELECT {text}\n   FROM t1352;",)]


# The deparser kept the parentheses of a list of nodes, where `c_expr` in
# gram.y needs them for all but a parameter, a `(SELECT ...)` and a
# subscripted column: each of these was 42601 at the `[`.
@pytest.mark.backlog_fixed("RP-1352")
@pytest.mark.parametrize(
    ("expr", "value", "printed"),
    [
        ("(array[k, 5])[2]", 5, "(ARRAY[t1352.k, 5])[2]"),
        ("(array[1, 2, 3])[2:3]", [2, 3], "(ARRAY[1, 2, 3])[2:3]"),
        ("((array[1, 2, 3])[2:3])[1]", 2, "((ARRAY[1, 2, 3])[2:3])[1]"),
        ("(array(select 1))[1]", 1, "(ARRAY( SELECT 1))[1]"),
        ("(coalesce(arr, array[0]))[1]", 10, "(COALESCE(t1352.arr, ARRAY[0]))[1]"),
        ("(greatest(arr, array[0]))[1]", 10, "(GREATEST(t1352.arr, ARRAY[0]))[1]"),
        ("(least(arr, array[0]))[1]", 0, "(LEAST(t1352.arr, ARRAY[0]))[1]"),
        (
            "(case when k = 1 then arr end)[2]",
            20,
            "(\n        CASE\n            WHEN (t1352.k = 1) THEN t1352.arr\n"
            "            ELSE NULL::integer[]\n        END)[2]",
        ),
        ("(array[1, 2])[1] + 1", 2, "((ARRAY[1, 2])[1] + 1)"),
    ],
)
def test_view_over_a_subscripted_expression(
    dsn: str, expr: str, value: object, printed: str
) -> None:
    got = _view(dsn, f"select {expr} as x from t1352")
    assert got == (None, [(value,)], _printed(f"{printed} AS x"))


# The same for a field selected from the expression (42601 at the `.`), and
# for a subscripted COLLATE.
@pytest.mark.backlog_fixed("RP-1352")
@pytest.mark.parametrize(
    ("expr", "value"),
    [
        ("(coalesce(c, c)).a", 5),
        ("(case when true then c end).a", 5),
        ("((array[c])[1]).a", 5),
        ("((array['x', 'y'] collate \"C\"))[2]", "y"),
    ],
)
def test_view_over_a_field_or_collated_element(dsn: str, expr: str, value: object) -> None:
    got = _view(dsn, f"select {expr} as x from t1352")
    assert got[:2] == (None, [(value,)])


# The printer named an unaliased subscripted target `"?column?"`, so the
# view it printed had another column name; in a subquery it left the name
# out, or the whole view fell back to its text as written.
@pytest.mark.backlog_fixed("RP-1602")
def test_pg_get_viewdef_names_a_subscripted_column(dsn: str) -> None:
    got = [
        _view(dsn, q)[2]
        for q in (
            "select arr[1] from t1352",
            "select (array[k, 5])[1] from t1352",
            "select (array(select arr[1] from t1352))[1] as x from t1352",
            "select x.arr from (select arr[2] from t1352) x",
        )
    ]
    assert got == [
        _printed("t1352.arr[1] AS arr"),
        _printed('(ARRAY[t1352.k, 5])[1] AS "array"'),
        _printed("(ARRAY( SELECT t1352_1.arr[1] AS arr\n           FROM t1352 t1352_1))[1] AS x"),
        [(" SELECT x.arr\n   FROM ( SELECT t1352.arr[2] AS arr\n           FROM t1352) x;",)],
    ]


# A view over a jsonb subscript printed its text as written.
@pytest.mark.backlog_fixed("RP-1603")
def test_pg_get_viewdef_of_a_jsonb_subscript(dsn: str) -> None:
    got = [
        _view(dsn, f"select {e} as x from t1352")[2]
        for e in ("j['a']", "j['a'][0]", "(coalesce(j, j))['a']", "j[k + 1]", "j[txt]")
    ]
    assert got == [
        _printed("t1352.j['a'::text] AS x"),
        _printed("t1352.j['a'::text][0] AS x"),
        _printed("(COALESCE(t1352.j, t1352.j))['a'::text] AS x"),
        _printed("t1352.j[(t1352.k + 1)] AS x"),
        _printed("t1352.j[t1352.txt] AS x"),
    ]


# A subscript's implicit cast printed (`arr[(t1352.s)::integer]`), where
# `printSubscripts` leaves it out; in EXPLAIN too, where a constant's is
# folded.
@pytest.mark.backlog_fixed("RP-1604")
def test_a_subscripts_implicit_cast_is_not_printed(dsn: str) -> None:
    got: list[Any] = [
        _view(dsn, f"select {e} as x from t1352")[2]
        for e in ("arr[s]", "arr[s:k]", "arr[1.4]", "arr[s::int]", "j[s]", "j[v]")
    ]
    with psycopg.connect(dsn, autocommit=True) as c:
        for where in ("arr[s] = 5", "arr[1::smallint] = 5"):
            got.append(_ask(c, f"explain (costs off) select * from t1352 where {where}"))
    assert got == [
        _printed("t1352.arr[t1352.s] AS x"),
        _printed("t1352.arr[t1352.s:t1352.k] AS x"),
        _printed("t1352.arr[1.4] AS x"),
        _printed("t1352.arr[(t1352.s)::integer] AS x"),
        _printed("t1352.j[t1352.s] AS x"),
        _printed("t1352.j[t1352.v] AS x"),
        [("Seq Scan on t1352",), ("  Filter: (arr[s] = 5)",)],
        [("Seq Scan on t1352",), ("  Filter: (arr[1] = 5)",)],
    ]


@pytest.mark.backlog_fixed("RP-1605")
def test_a_subscripted_field_of_a_composite(dsn: str) -> None:
    """PostgreSQL 15.20's `transformIndirection` applies the subscripts
    after the field selection. Each was 0A000 `this field selection is not
    supported yet`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        got = [
            _ask(c, f"select {e} from t1352")
            for e in ("(c).b[2]", "(c).b[1:1]", "(row(1, array[2, 3])::ct1352).b[1]")
        ]
    assert got == [[(7,)], [([6],)], [(2,)]]


@pytest.mark.backlog_fixed("RP-1605")
def test_a_view_over_a_subscripted_field_of_a_composite(dsn: str) -> None:
    """15.20 reads the view, types `x` as `integer`, and prints the
    subscript on the field selection with no parentheses of its own.
    The view was created with `x` typed `integer[]` and failed when read."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop view if exists v1352")
        c.execute("create view v1352 as select (c).b[2] as x, (c).b[1:1] as y from t1352")
        got = (
            _ask(c, "select * from v1352"),
            _ask(
                c,
                "select atttypid::regtype::text from pg_attribute"
                " where attrelid = 'v1352'::regclass order by attnum",
            ),
            _ask(c, "select pg_get_viewdef('v1352'::regclass)"),
        )
        c.execute("drop view v1352")
    assert got == (
        [(7, [6])],
        [("integer",), ("integer[]",)],
        _printed("(t1352.c).b[2] AS x,\n    (t1352.c).b[1:1] AS y"),
    )


@pytest.mark.backlog_fixed("RP-1606")
def test_pg_get_viewdef_of_a_composite_field(dsn: str) -> None:
    """PostgreSQL 15.20 qualifies the column under the field selection.
    The printer typed only a built-in call's field, so this one fell back
    to the stored text, `(c).a`."""
    got = _view(dsn, "select (c).a as x from t1352")[2]
    assert got == _printed("(t1352.c).a AS x")


@pytest.mark.backlog_fixed("RP-1607")
def test_pg_get_viewdef_of_a_collate(dsn: str) -> None:
    """A COLLATE printed as written; PostgreSQL's CollateExpr arm now."""
    got = _view(dsn, 'select txt collate "C" as x from t1352')[2]
    assert got == _printed('(t1352.txt COLLATE "C") AS x')


# PostgreSQL 15.20, plain and pretty: a COLLATE over an operator, inside a
# call, of "default", and under a comparison.
_COLLATES = (
    'select (txt || \'a\') collate "C" as a, upper(txt collate "C") as b,'
    ' txt collate "default" as c, txt collate "C" < \'x\' as d from t1352'
)


@pytest.mark.backlog_fixed("RP-1607")
def test_pg_get_viewdef_of_collates_plain_and_pretty(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop view if exists v1352")
        c.execute(f"create view v1352 as {_COLLATES}")
        got = [_ask(c, f"select pg_get_viewdef('v1352'::regclass{p})") for p in ("", ", true")]
        c.execute("drop view v1352")
    assert got == [
        [
            (
                " SELECT ((t1352.txt || 'a'::text) COLLATE \"C\") AS a,\n"
                '    upper((t1352.txt COLLATE "C")) AS b,\n'
                '    (t1352.txt COLLATE "default") AS c,\n'
                "    ((t1352.txt COLLATE \"C\") < 'x'::text) AS d\n"
                "   FROM t1352;",
            )
        ],
        [
            (
                " SELECT (t1352.txt || 'a'::text) COLLATE \"C\" AS a,\n"
                '    upper(t1352.txt COLLATE "C") AS b,\n'
                '    t1352.txt COLLATE "default" AS c,\n'
                "    (t1352.txt COLLATE \"C\") < 'x'::text AS d\n"
                "   FROM t1352;",
            )
        ],
    ]


@pytest.mark.backlog_fixed("RP-1608")
def test_pg_get_viewdef_of_a_users_function(dsn: str) -> None:
    got = _view(dsn, "select fi1352(k) as x from t1352")[2]
    assert got == _printed("fi1352(t1352.k) AS x")


@pytest.mark.backlog_fixed("RP-1609")
def test_an_untyped_literal_array_subscript(dsn: str) -> None:
    """An untyped literal subscript was coerced to `int4`, as 15.20 does."""
    with psycopg.connect(dsn, autocommit=True) as c:
        got = [_ask(c, f"select arr[{s}] from t1352") for s in ("'1'", "'x'")]
    assert got == [[(10,)], ("22P02", 'invalid input syntax for type integer: "x"')]


@pytest.mark.backlog_fixed("RP-1609")
def test_array_subscript_errors_are_placed(dsn: str) -> None:
    """15.20 places a bad literal and a non-integer subscript at the subscript."""
    got = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in ("select arr['x'] from t1352", "select arr[txt] from t1352"):
            try:
                c.execute(q)
                got.append(None)
            except psycopg.Error as e:
                got.append((e.sqlstate, e.diag.statement_position))
        rows = _ask(c, "select arr['1':'2'], arr[' 2 '] from t1352")
    assert got == [("22P02", "12"), ("42804", "12")]
    assert rows == [([10, 20], 20)]


@pytest.mark.backlog_fixed("RP-1610")
def test_pg_get_expr_of_a_constant_expression_default(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists d1352")
        c.execute(
            "create table d1352 (a int default (array[4, 5])[2],"
            " b int[] default array[4, 5], c int default coalesce(null, 3))"
        )
        got = _ask(
            c,
            "select pg_get_expr(adbin, adrelid) from pg_attrdef"
            " where adrelid = 'd1352'::regclass order by adnum",
        )
        c.execute("drop table d1352")
    assert got == [("(ARRAY[4, 5])[2]",), ("ARRAY[4, 5]",), ("COALESCE(NULL::integer, 3)",)]


@pytest.mark.backlog_fixed("RP-1610")
def test_pg_get_expr_of_more_constant_expression_defaults(dsn: str) -> None:
    """A slice, text elements and a COALESCE whose NULLs take a numeric type
    print as written, as PostgreSQL 15.20 prints them."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists d1610")
        c.execute(
            "create table d1610 (a numeric default coalesce(null, 1, 2.5),"
            " b text default coalesce(null, 'x'), c int[] default (array[1, 2, 3])[1:2],"
            " d text[] default array['a', 'b'], e int default coalesce(null, null, 3))"
        )
        got = _ask(
            c,
            "select pg_get_expr(adbin, adrelid) from pg_attrdef"
            " where adrelid = 'd1610'::regclass order by adnum",
        )
        c.execute("drop table d1610")
    assert got == [
        ("COALESCE(NULL::numeric, (1)::numeric, 2.5)",),
        ("COALESCE(NULL::text, 'x'::text)",),
        ("(ARRAY[1, 2, 3])[1:2]",),
        ("ARRAY['a'::text, 'b'::text]",),
        ("COALESCE(NULL::integer, NULL::integer, 3)",),
    ]


@pytest.mark.backlog_fixed("RP-1611")
def test_explain_orders_a_subscripted_qual_by_cost(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as c:
        got = _ask(c, "explain (costs off) select * from t1352 where arr[1] = 5 and txt is null")
    assert got == [
        ("Seq Scan on t1352",),
        ("  Filter: ((txt IS NULL) AND (arr[1] = 5))",),
    ]
