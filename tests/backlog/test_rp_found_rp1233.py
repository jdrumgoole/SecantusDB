"""Tests of divergences found while working RP-1233 (a PL/pgSQL parameter of
a schema-qualified type lost its argument).

The expected answers were measured on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_SETUP = (
    'drop schema if exists "S1233" cascade',
    "drop schema if exists low1233 cascade",
    'create schema "S1233"',
    "create schema low1233",
    'create type "S1233"."T" as enum (\'b\')',
    'create type "S1233"."sp ace" as enum (\'s\')',
    'create type "S1233"."a(b" as enum (\'p\')',
    'create type "S1233"."q""q" as enum (\'q\')',
    'create type "S1233"."Arr" as enum (\'r\')',
    "create type low1233.t as enum ('lt')",
    "create type low1233.c as (a int, b text)",
    "create type low1233.\"do.t1233\" as enum ('d')",
    "create type low1233.\"Date\" as enum ('dd')",
    "create domain low1233.d as int",
)


@pytest.fixture
def conn(rust_pg: object) -> Iterator[psycopg.Connection[Any]]:
    """A connection whose schemas are made afresh. The functions go in
    `low1233`, which is first on the path only where a test says so."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for s in _SETUP:
            c.execute(s)
        try:
            yield c
        finally:
            c.execute("reset search_path")
            c.execute('drop schema "S1233" cascade')
            c.execute("drop schema low1233 cascade")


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


def _function(params: str, body: str, returns: str = "returns text") -> str:
    return (
        f"create function low1233.f({params}) {returns} language plpgsql as $$ begin {body} end $$"
    )


@pytest.mark.parametrize(
    ("type_", "value"),
    [
        ('"S1233"."T"', "b"),
        ("low1233.t", "lt"),
        ('"S1233"."sp ace"', "s"),
        ('"S1233"."a(b"', "p"),
        ('"S1233"."q""q"', "q"),
        ("low1233.d", "5"),
    ],
)
@pytest.mark.parametrize("name", ["x", ""])
@pytest.mark.backlog_fixed("RP-1233")
def test_a_qualified_parameter_type_keeps_its_argument(
    conn: psycopg.Connection[Any], name: str, type_: str, value: str
) -> None:
    """A schema-qualified type that needs no quoting (`low1233.t`) lost its
    argument too, so quoting the name alone was not the fix."""
    ref = name or "$1"
    got = _answer(
        conn,
        _function(f"{name} {type_}", f"return pg_typeof({ref})::text || ' ' || {ref}::text;"),
        f"select low1233.f('{value}')",
    )
    assert got == [(f"{type_} {value}",)]


@pytest.mark.backlog_fixed("RP-1233")
def test_a_parameter_type_named_by_a_reserved_word(conn: psycopg.Connection[Any]) -> None:
    """Each use of the parameter is cast to its type, by a name the grammar
    refuses unquoted."""
    got = _answer(
        conn,
        'drop type if exists public."order" cascade',
        "create type public.\"order\" as enum ('o')",
        _function('x "order"', "return pg_typeof(x)::text || ' ' || x::text;"),
        "select low1233.f('o')",
    )
    conn.execute('drop type if exists public."order" cascade')
    assert got == [('"order" o',)]


@pytest.mark.backlog_fixed("RP-1233")
def test_the_next_parameter_keeps_its_own_argument(conn: psycopg.Connection[Any]) -> None:
    """The argument of the qualified type was bound to the parameter after
    it."""
    got = _answer(
        conn,
        _function("x low1233.t, y int", "return x::text || y;"),
        "select low1233.f('lt', 9)",
    )
    assert got == [("lt9",)]


@pytest.mark.backlog_fixed("RP-1233")
def test_a_qualified_type_in_every_parameter_mode(conn: psycopg.Connection[Any]) -> None:
    """INOUT, OUT, VARIADIC and a procedure's parameter, and `%TYPE` of one:
    each was a record, or had its type's name folded."""
    t = '"S1233"."T"'
    drop = "drop routine low1233.f"
    got = [
        _answer(conn, _function(f"inout x {t}", "x := x;", ""), "select low1233.f('b')"),
        _answer(conn, drop, _function(f"out x {t}", "x := 'b';", ""), "select low1233.f()"),
        _answer(
            conn,
            drop,
            _function(f"variadic x {t}[]", "return x::text;"),
            "select low1233.f('b', 'b')",
        ),
        _answer(
            conn,
            drop,
            f"create function low1233.f(x {t}) returns text language plpgsql as "
            "$$ declare v x%type; begin v := x; return pg_typeof(v)::text || v; end $$",
            "select low1233.f('b')",
        ),
        _answer(
            conn,
            drop,
            f"create procedure low1233.f(inout x {t}) language plpgsql as $$ begin x := x; end $$",
            "call low1233.f('b')",
        ),
    ]
    assert got == [[("b",)], [("b",)], [("{b,b}",)], [('"S1233"."T"b',)], [("b",)]]


@pytest.mark.parametrize(
    "name", ['"MyArg"', '"select"', '"a b"', '"q""q"', '"order"', '"out"', '"variadic"']
)
@pytest.mark.backlog_fixed("RP-1477")
def test_a_parameter_name_that_needs_quotes(conn: psycopg.Connection[Any], name: str) -> None:
    """The name was written back unquoted: folded (42703 in the body), a
    parameter mode, or a syntax error that refused the CREATE."""
    got = _answer(
        conn,
        _function(f"{name} int", f"return {name} + 1;", "returns int"),
        "select low1233.f(7)",
    )
    assert got == [(8,)]


@pytest.mark.backlog_fixed("RP-1478")
def test_the_one_byte_char_is_not_character(conn: psycopg.Connection[Any]) -> None:
    """A parameter and a variable of type `"char"` were `character`."""
    got = _answer(
        conn,
        'create function low1233.f(x "char") returns text language plpgsql as '
        "$$ declare v \"char\" := x; begin return pg_typeof(x)::text || ' ' || "
        "pg_typeof(v)::text || ' ' || v::text; end $$",
        "select low1233.f('c')",
    )
    assert got == [('"char" "char" c',)]


@pytest.mark.parametrize(
    ("params", "returns"),
    [
        ("y int", 'returns table (x int, "Q" int)'),
        ('y int, out x int, out "Q" int', "returns setof record"),
    ],
)
@pytest.mark.backlog_fixed("RP-1479")
def test_a_bare_return_next_returns_the_out_parameters(
    conn: psycopg.Connection[Any], params: str, returns: str
) -> None:
    """Each bare RETURN NEXT added no row: the function returned none."""
    got = _answer(
        conn,
        _function(
            params,
            'for i in 1..2 loop x := i; "Q" := y * i; return next; end loop;',
            returns,
        ),
        "select * from low1233.f(3)",
    )
    assert got == [(1, 3), (2, 6)]


@pytest.mark.backlog_fixed("RP-1469")
def test_composite_parameter_is_a_record(conn: psycopg.Connection[Any]) -> None:
    """Its fields were not read or assigned: `x.b` was 42P01 and CREATE
    refused `x.a := 5` (42601). `z` and `(5,z)` on 15.20."""
    got = [
        _answer(conn, _function("x low1233.c", "return x.b;"), "select low1233.f(row(1, 'z'))"),
        _answer(
            conn,
            "drop function if exists low1233.f",
            _function("x low1233.c", "x.a := 5; return x::text;"),
            "select low1233.f(row(1, 'z'))",
        ),
    ]
    assert got == [[("z",)], [("(5,z)",)]]


@pytest.mark.parametrize(
    ("statements", "expected"),
    [
        # INOUT, OUT and a procedure's parameter are records too.
        (
            (
                "create function low1233.f(inout x low1233.c) language plpgsql as "
                "$$ begin x.a := x.a + 1; end $$",
                "select low1233.f(row(1, 'q'))::text",
            ),
            [("(2,q)",)],
        ),
        (
            (
                "create function low1233.f(x low1233.c, out y low1233.c) language plpgsql "
                "as $$ begin y := x; y.b := 'o'; end $$",
                "select low1233.f(row(1, 'q'))::text",
            ),
            [("(1,o)",)],
        ),
        (
            (
                "create procedure low1233.p(inout x low1233.c) language plpgsql as "
                "$$ begin x.b := 'pp'; end $$",
                "call low1233.p(row(1, 'q'))",
            ),
            [("(1,pp)",)],
        ),
        # `$1.b`, and the function's label: `f.x` and `f.x.b`.
        ((_function("low1233.c", "return $1.b;"), "select low1233.f(row(1, 'q'))"), [("q",)]),
        (
            (
                _function("x low1233.c", "return f.x::text || f.x.b;"),
                "select low1233.f(row(1, 'q'))",
            ),
            [("(1,q)q",)],
        ),
        # SELECT INTO it, assigned whole, NULL, and a row of other types.
        (
            (
                _function("x low1233.c", "select 4, 'u' into x; return x::text;"),
                "select low1233.f(row(1, 'q'))",
            ),
            [("(4,u)",)],
        ),
        (
            (
                "create function low1233.f(x low1233.c) returns text language plpgsql as "
                "$$ declare y low1233.c; begin y := x; x := row(7, 'k'); "
                "return y::text || x::text; end $$",
                "select low1233.f(row(1, 'q'))",
            ),
            [("(1,q)(7,k)",)],
        ),
        (
            (
                _function("x low1233.c", "x := null; return coalesce(x.a::text, 'n');"),
                "select low1233.f(row(1, 'q'))",
            ),
            [("n",)],
        ),
        (
            (
                _function("x low1233.c", "x := row(1); return x::text;"),
                "select low1233.f(row(1, 'q'))",
            ),
            [("(1,)",)],
        ),
        (
            (
                _function("x low1233.c", "x := row('a', 'b'); return 1;"),
                "select low1233.f(row(1, 'q'))",
            ),
            ("22P02", 'invalid input syntax for type integer: "a"'),
        ),
        # A value of no composite type goes through the row type's input.
        (
            (
                _function("x low1233.c", "x := 5; return 1;"),
                "select low1233.f(row(1, 'q'))",
            ),
            ("22P02", 'malformed record literal: "5"'),
        ),
        (
            (
                _function("x low1233.c", "return x.zz;"),
                "select low1233.f(row(1, 'q'))",
            ),
            ("42703", 'record "x" has no field "zz"'),
        ),
    ],
)
@pytest.mark.backlog_fixed("RP-1469")
def test_composite_parameter_record_shapes(
    conn: psycopg.Connection[Any], statements: tuple[str, ...], expected: Any
) -> None:
    """Each answer measured on a private 15.20 cluster."""
    assert _answer(conn, *statements) == expected


@pytest.mark.backlog_fixed("RP-1780")
def test_into_a_list_with_the_first_parameter(conn: psycopg.Connection[Any]) -> None:
    """The dump leaves a zero `varno` out, and the field it names, the
    first parameter, was dropped from the INTO list: `x, y` took `5, 6` as
    `y := 5` (`1,5`), and `select 5 into x` left `x` alone (`1`). `5,6` and
    `5` on 15.20."""
    got = [
        _answer(
            conn,
            _function("x int, y int", "select 5, 6 into x, y; return x || ',' || y;"),
            "select low1233.f(1, 2)",
        ),
        _answer(
            conn,
            "drop function if exists low1233.f",
            _function("x int", "select 5 into x; return x;"),
            "select low1233.f(1)",
        ),
    ]
    assert got == [[("5,6",)], [("5",)]]


@pytest.mark.backlog_fixed("RP-1470")
def test_pg_typeof_quotes_an_array_element(conn: psycopg.Connection[Any]) -> None:
    """`"S1233"."Arr"[]` on 15.20; `secantusd-pg` said `S1233.Arr[]`."""
    got = _answer(conn, 'select pg_typeof(null::"S1233"."Arr"[])::text')
    assert got == [('"S1233"."Arr"[]',)]


@pytest.mark.backlog_fixed("RP-1471")
def test_quoted_bit_has_no_length(conn: psycopg.Connection[Any]) -> None:
    """`"bit"` is the type with no modifier: all three answer `101` on 15.20.
    `secantusd-pg` answered `1`, fitting a cast with no modifier to
    `bit(1)`, and bound a parameter of `bit(3)` -- type `bit` -- as `::bit`,
    the grammar's `bit(1)`."""
    got = [
        _answer(conn, "select '101'::\"bit\"::text, '101'::pg_catalog.\"bit\"::text"),
        _answer(conn, _function("x bit(3)", "return x::text;"), "select low1233.f('101')"),
    ]
    assert got == [[("101", "101")], [("101",)]]


@pytest.mark.backlog_fixed("RP-1471")
def test_every_binding_of_an_unmodified_bit_keeps_its_bits(
    conn: psycopg.Connection[Any],
) -> None:
    """On 15.20: a SQL function's `bit` parameter named in its body (`1013`),
    a PL/pgSQL `bit[]` parameter (`{101,11}`), a variable declared `"bit"`
    (`10101`) and an assignment to a `bit(3)` parameter (`10101`) keep every
    bit; a variable declared with a bare `bit` is `bit(1)` and refuses
    `B'101'`. `secantusd-pg` bound each as `::bit`, the grammar's `bit(1)`."""
    got = [
        _answer(
            conn,
            "create function low1233.f(x bit) returns text language sql as "
            "$$ select x::text || length(x) $$",
            "select low1233.f('101')",
        ),
        _answer(
            conn,
            "drop function if exists low1233.f",
            _function("x bit[]", "return x::text;"),
            "select low1233.f('{101,11}')",
        ),
        _answer(
            conn,
            "drop function if exists low1233.f",
            _function('x "bit"', 'declare y "bit"; begin y := x; return y::text; end;'),
            "select low1233.f(B'10101')",
        ),
        _answer(
            conn,
            "drop function if exists low1233.f",
            _function("x bit(3)", "x := B'10101'; return x::text;"),
            "select low1233.f('101')",
        ),
        _answer(
            conn,
            "drop function if exists low1233.f",
            _function("", "declare y bit; begin y := B'101'; return y::text; end;"),
            "select low1233.f()",
        ),
    ]
    assert got == [
        [("1013",)],
        [("{101,11}",)],
        [("10101",)],
        [("10101",)],
        ("22026", "bit string length 3 does not match type bit(1)"),
    ]


@pytest.mark.backlog_fixed("RP-1472")
def test_call_finds_a_domain_parameter(conn: psycopg.Connection[Any]) -> None:
    """`call p(4)` found `p(x d)`, `d` over `int`, as on 15.20, and its
    output column went out as `int4`; it was 42883."""
    got = _answer(
        conn,
        "create procedure low1233.p(inout x low1233.d) language plpgsql as "
        "$$ begin x := x + 1; end $$",
        "call low1233.p(4)",
    )
    assert got == [(5,)]


@pytest.mark.parametrize(
    ("call", "expected"),
    [
        ("call low1233.o(4)", ("42725", "procedure low1233.o(integer) is not unique")),
        ("call low1233.o('4')", ("42725", "procedure low1233.o(unknown) is not unique")),
        ("call low1233.o(4::int8)", [(2,)]),
        ("call low1233.o(4::low1233.d)", [(1,)]),
        ("call low1233.o(4::int2::low1233.d)", [(1,)]),
    ],
)
@pytest.mark.backlog_fixed("RP-1472")
def test_call_narrows_a_domain_parameter_by_its_base(
    conn: psycopg.Connection[Any], call: str, expected: Any
) -> None:
    """`o(d)` beside `o(int8)`: the domain had its base's (numeric) category
    and is never preferred, as on 15.20; `call o('4')` was 0A000 (no type
    category)."""
    got = _answer(
        conn,
        "create procedure low1233.o(inout x low1233.d) language plpgsql as $$ begin x := 1; end $$",
        "create procedure low1233.o(inout x int8) language plpgsql as $$ begin x := 2; end $$",
        call,
    )
    assert got == expected


@pytest.mark.backlog_fixed("RP-1473")
def test_a_dot_in_a_parameter_type_name(conn: psycopg.Connection[Any]) -> None:
    """`d` on 15.20; `secantusd-pg` raised 3F000, `schema "do" does not
    exist`, for `public."do.t1233"`: the interpreter's cast split the
    type's catalog key `do.t1233` at its dot."""
    got = _answer(
        conn,
        'drop type if exists public."do.t1233" cascade',
        "create type public.\"do.t1233\" as enum ('d')",
        _function('x public."do.t1233"', "return x::text;"),
        "select low1233.f('d')",
    )
    conn.execute('drop type if exists public."do.t1233" cascade')
    assert got == [("d",)]


@pytest.mark.backlog_fixed("RP-1473")
def test_a_dot_in_a_type_name_wherever_plpgsql_declares_it(
    conn: psycopg.Connection[Any],
) -> None:
    """Every PL/pgSQL use of a type with a dot in its name, as 15.20 answers:
    an array parameter, a DECLARE written qualified, a TABLE column, an OUT
    parameter, and another schema's type of the same name, on and off the
    path. Each raised 3F000 (`schema "do" does not exist`)."""
    conn.execute('drop type if exists public."do.t1233" cascade')
    conn.execute("create type public.\"do.t1233\" as enum ('d')")

    def f(signature: str, body: str, call: str) -> Any:
        return _answer(
            conn,
            f"create function low1233.{signature} language plpgsql as $$ {body} $$",
            call,
        )

    try:
        got = [
            f(
                'a(x public."do.t1233"[]) returns text',
                "begin return pg_typeof(x)::text || x::text; end",
                "select low1233.a('{d}')",
            ),
            f(
                "b() returns text",
                'declare v public."do.t1233"; '
                "begin v := 'd'; return pg_typeof(v)::text || v::text; end",
                "select low1233.b()",
            ),
            f(
                'c() returns table (y public."do.t1233")',
                "begin y := 'd'; return next; end",
                "select y::text from low1233.c()",
            ),
            f(
                'o(out y public."do.t1233")',
                "begin y := 'd'; end",
                "select low1233.o()::text",
            ),
            f(
                'l(x low1233."do.t1233") returns text',
                "begin return pg_typeof(x)::text || x::text; end",
                "select low1233.l('d')",
            ),
            _answer(conn, "set search_path = low1233, public", "select low1233.l('d')"),
        ]
    finally:
        conn.execute("reset search_path")
        conn.execute('drop type public."do.t1233" cascade')
    assert got == [
        [('"do.t1233"[]{d}',)],
        [('"do.t1233"d',)],
        [("d",)],
        [("d",)],
        [('low1233."do.t1233"d',)],
        [('"do.t1233"d',)],
    ]


@pytest.mark.backlog_fixed("RP-1789")
def test_a_dot_in_a_type_name_prints_whole(conn: psycopg.Connection[Any]) -> None:
    """`format_type`, `pg_typeof` and `::regtype::text` of a type with a dot
    in its name, as 15.20 prints them: `"do.t1233"`, and `low1233."do.t1233"`
    off the path. `secantusd-pg` printed `"do".t1233`, split at the dot."""
    conn.execute('drop type if exists public."do.t1233" cascade')
    conn.execute("create type public.\"do.t1233\" as enum ('d')")
    try:
        got = [
            _answer(
                conn,
                "select pg_typeof('d'::public.\"do.t1233\")::text, "
                "format_type('public.\"do.t1233\"'::regtype, null), "
                "'public.\"do.t1233\"[]'::regtype::text, "
                "pg_typeof('d'::low1233.\"do.t1233\")::text",
            ),
            _answer(
                conn,
                "set search_path = low1233",
                "select pg_typeof('d'::public.\"do.t1233\")::text, "
                "pg_typeof('d'::low1233.\"do.t1233\")::text",
            ),
        ]
    finally:
        conn.execute("reset search_path")
        conn.execute('drop type public."do.t1233" cascade')
    assert got == [
        [('"do.t1233"', '"do.t1233"', '"do.t1233"[]', 'low1233."do.t1233"')],
        [('public."do.t1233"', '"do.t1233"')],
    ]


@pytest.mark.backlog_fixed("RP-1474")
def test_an_array_table_column(conn: psycopg.Connection[Any]) -> None:
    """`{1,2}` on 15.20; `secantusd-pg` read the column as its element."""
    got = _answer(
        conn,
        _function("", "x := '{1,2}'; return next;", "returns table (x int[])"),
        "select * from low1233.f()",
    )
    assert got == [([1, 2],)]


@pytest.mark.backlog_fixed("RP-1475")
def test_a_type_named_like_a_built_in(conn: psycopg.Connection[Any]) -> None:
    """An enum `"Date"` is not the built-in `date`, on 15.20. The parameter
    was `date` (`oid_of_name` folded the key `Date`), and the variable
    could not be found off `public`."""
    got = [
        _answer(
            conn,
            "set search_path = low1233, public",
            _function('x "Date"', "return pg_typeof(x)::text;"),
            "select low1233.f('dd')",
        ),
        _answer(
            conn,
            "drop function low1233.f",
            "create function low1233.f() returns text language plpgsql as "
            "$$ declare v \"Date\"; begin v := 'dd'; return v::text; end $$",
            "select low1233.f()",
        ),
    ]
    assert got == [[('"Date"',)], [("dd",)]]


@pytest.mark.backlog_fixed("RP-1476")
@pytest.mark.parametrize(
    ("returns", "expected"),
    [("returns text", "true"), ("returns varchar", "true"), ("returns name", "t")],
)
def test_a_boolean_returned_as_text(
    conn: psycopg.Connection[Any], returns: str, expected: str
) -> None:
    """A RETURN value was not cast to the function's result type: a boolean
    returned as `text` was `t`, its output function's text. The function
    casts it as it exits (`exec_cast_value`), by the assignment rule:
    `booltext` to `text` and `varchar`, I/O conversion to `name`, which
    `pg_cast` does not reach from `boolean` (15.20)."""
    got = _answer(conn, _function("x int", "return x is null;", returns), "select low1233.f(null)")
    assert got == [(expected,)]


@pytest.mark.backlog_fixed("RP-1476")
@pytest.mark.parametrize("handled", [False, True])
def test_a_boolean_returned_as_integer(conn: psycopg.Connection[Any], handled: bool) -> None:
    """`boolean` has only an explicit cast to `int4`, so the RETURN value
    reaches the result type by I/O conversion and `t` is 22P02; it was 1.
    The cast runs once the body has exited, so an EXCEPTION clause around
    the RETURN does not catch it, and its one CONTEXT frame names the cast
    (15.20)."""
    body = (
        "begin return x is null; exception when others then return 7; end;"
        if handled
        else "return x is null;"
    )
    conn.execute(_function("x int", body, "returns int"))
    with pytest.raises(psycopg.Error) as e:
        conn.execute("select low1233.f(null)")
    assert (e.value.sqlstate, e.value.diag.message_primary, e.value.diag.context) == (
        "22P02",
        'invalid input syntax for type integer: "t"',
        "PL/pgSQL function low1233.f(integer) while casting return value to function's return type",
    )


@pytest.mark.backlog_fixed("RP-1802")
def test_a_boolean_cast_to_name(conn: psycopg.Connection[Any]) -> None:
    """`pg_cast` reaches `name` only from the string types, so a boolean
    or an inet is cast by its output function's text: `false::name` was
    `false` and the inet kept the `/32` of `text(inet)` (15.20)."""
    got = _answer(conn, "select false::name, '1.2.3.4'::inet::name, '1.2.3.4'::inet::text")
    assert got == [("f", "1.2.3.4", "1.2.3.4/32")]
