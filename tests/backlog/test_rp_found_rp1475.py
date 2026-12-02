"""Tests of divergences found while working RP-1475 (a user type named like
a built-in in another case, `"Date"`, was taken for the built-in).

The expected answers were measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_SETUP = (
    "drop schema if exists low1475 cascade",
    'drop type if exists public."Date" cascade',
    'drop type if exists public."Foo" cascade',
    "create schema low1475",
    "create type low1475.\"Date\" as enum ('dd')",
    "create type low1475.\"Foo\" as enum ('a')",
    "create type low1475.e as enum ('a')",
    "create type low1475.\"E E\" as enum ('a')",
    "create type public.\"Date\" as enum ('pd')",
    "create type public.\"Foo\" as enum ('pa')",
)


@pytest.fixture
def conn(rust_pg: object) -> Iterator[psycopg.Connection[Any]]:
    """A connection whose types are made afresh: `"Date"` and `"Foo"` in
    both `public` and `low1475`, which is on the path only where a test sets
    it."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for s in _SETUP:
            c.execute(s)
        try:
            yield c
        finally:
            c.execute("reset search_path")
            c.execute("drop schema low1475 cascade")
            c.execute('drop type public."Date" cascade')
            c.execute('drop type public."Foo" cascade')


def _answer(c: psycopg.Connection[Any], *statements: str) -> Any:
    """The last statement's rows, or the first error's SQLSTATE and text."""
    rows: Any = None
    for s in statements:
        try:
            cur = c.execute(s)
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary)
        rows = cur.fetchall() if cur.description else None
    return rows


@pytest.mark.backlog_fixed("RP-1475")
def test_a_type_named_like_a_built_in_in_sql(conn: psycopg.Connection[Any]) -> None:
    """Outside PL/pgSQL too: a cast, a column and a SQL function's result
    of `public."Date"` were `date` (`pg_typeof` said `date`, and `'dd'`
    went through date's input, 22007), and with `low1475` first on the path
    the cast took `public`'s labels."""
    got = [
        _answer(conn, "select 'pd'::\"Date\"::text, pg_typeof('pd'::\"Date\")::text"),
        _answer(
            conn,
            'create table low1475.t (x "Date", y low1475."Date")',
            "insert into low1475.t values ('pd', 'dd')",
            "select x::text, y::text, pg_typeof(x)::text, pg_typeof(y)::text from low1475.t",
        ),
        _answer(
            conn,
            'create function low1475.r() returns "Date" language plpgsql as '
            "$$ begin return 'pd'; end $$",
            "select low1475.r()::text, pg_typeof(low1475.r())::text",
        ),
        _answer(
            conn,
            "set search_path = low1475, public",
            "select 'dd'::\"Date\"::text, pg_typeof('dd'::\"Date\")::text",
        ),
        _answer(
            conn,
            "select to_regtype('\"Date\"')::text, to_regtype('Date')::text, "
            "to_regtype('INT4[]')::text, 'Integer'::regtype::text",
        ),
    ]
    assert got == [
        [("pd", '"Date"')],
        [("pd", "dd", '"Date"', 'low1475."Date"')],
        [("pd", '"Date"')],
        [("dd", '"Date"')],
        [('"Date"', "date", "integer[]", "integer")],
    ]


@pytest.mark.backlog_fixed("RP-1798")
def test_a_sql_function_parameter_of_a_quoted_type(conn: psycopg.Connection[Any]) -> None:
    """A body's reference to the parameter by name was bound as `$1::Foo`,
    which folds: `"Foo"` was 42704 `type "foo" does not exist` at CREATE,
    and `"Date"` read `'pd'` as a date (22007)."""

    def f(name: str, signature: str, body: str, call: str) -> Any:
        return _answer(
            conn,
            f"create function low1475.{name}({signature} language sql as $$ {body} $$",
            call,
        )

    got = [
        f(
            "s1",
            'x "Foo") returns text',
            "select pg_typeof(x)::text || x::text",
            "select low1475.s1('pa')",
        ),
        f(
            "s2",
            'x "Date") returns "Date"',
            "select x",
            "select low1475.s2('pd')::text, pg_typeof(low1475.s2('pd'))::text",
        ),
        f(
            "s3",
            'x "Foo"[]) returns text',
            "select x[1]::text || pg_typeof(x)::text",
            "select low1475.s3('{pa}')",
        ),
        f(
            "s4",
            "x bit(3), y int, z varchar(4)) returns text",
            "select x::text || y || z",
            "select low1475.s4(B'101', 2, 'abcd')",
        ),
    ]
    assert got == [
        [('"Foo"pa',)],
        [("pd", '"Date"')],
        [('pa"Foo"[]',)],
        [("1012abcd",)],
    ]


@pytest.mark.parametrize(
    ("statements", "expected"),
    [
        (("select 'x'::\"Foo\"",), 'invalid input value for enum "Foo": "x"'),
        (("select 'x'::low1475.e",), 'invalid input value for enum low1475.e: "x"'),
        (
            ("select 'x'::low1475.\"E E\"",),
            'invalid input value for enum low1475."E E": "x"',
        ),
        (
            ('create table low1475.te (c low1475."E E")', "select * from low1475.te where c < 'z'"),
            'invalid input value for enum low1475."E E": "z"',
        ),
        (
            ("set search_path = low1475, public", "select 'x'::\"Date\""),
            'invalid input value for enum "Date": "x"',
        ),
    ],
)
@pytest.mark.backlog_fixed("RP-1799")
def test_an_enum_input_error_quotes_its_name(
    conn: psycopg.Connection[Any], statements: tuple[str, ...], expected: str
) -> None:
    """The message names the type as `format_type_be` prints it: quoted,
    and qualified when it is not visible. It was the bare key, `Foo`."""
    assert _answer(conn, *statements) == ("22P02", expected)


@pytest.mark.backlog_fixed("RP-1800")
def test_a_declared_type_is_found_on_the_search_path(conn: psycopg.Connection[Any]) -> None:
    """A DECLARE's bare type name is looked up through the search path, as
    `TypenameGetTypid` does: `e` (only in `low1475`) was 42704 at CREATE,
    and `"Foo"` and `"Foo"[]` were `public`'s although `low1475` comes
    first. Off the path, `e` is 42704."""

    def f(name: str, declare: str, value: str) -> Any:
        return _answer(
            conn,
            f"create function low1475.{name}() returns text language plpgsql as "
            f"$$ declare v {declare}; begin v := '{value}'; "
            "return pg_typeof(v)::text || v::text; end $$",
            f"select low1475.{name}()",
        )

    off_path = f("k0", "e", "a")
    conn.execute("set search_path = low1475, public")
    got = [
        off_path,
        f("k1", "e", "a"),
        f("k2", '"Foo"', "a"),
        f("k3", '"Foo"[]', "{a}"),
        f("k4", 'public."Foo"', "pa"),
    ]
    assert got == [
        ("42704", 'type "e" does not exist'),
        [("ea",)],
        [('"Foo"a',)],
        [('"Foo"[]{a}',)],
        [('public."Foo"pa',)],
    ]
