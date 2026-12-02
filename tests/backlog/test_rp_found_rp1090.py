"""Tests of divergences found while working RP-1090 (a PL/pgSQL CONTEXT
label left a parameter type off the search path unqualified):

- a parameter of a quoted, mixed-case, schema-qualified type loses its
  argument;
- a function's label is fixed when CREATE FUNCTION validates it, not at its
  first call -- when a call's compile key is the validator's.

The expected answers were measured on PostgreSQL 15.19.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.mark.backlog_fixed("RP-1233")
def test_a_quoted_qualified_parameter_type_keeps_its_argument(dsn: str) -> None:
    """`g(x "S1090"."T")` called with `'b'` sees `x` as that enum on
    PostgreSQL 15.19: it returns `b` and `pg_typeof(x)` is `"S1090"."T"`,
    and the frame is `g("S1090"."T")`. `secantusd-pg` returned NULL, said
    `record`, and labelled it `g(t)`: libpg_query compiles a type of two
    name parts as a record, which no argument was bound to."""
    seen: list[tuple[str, str | None]] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute('drop schema if exists "S1090" cascade')
        c.execute('create schema "S1090"')
        c.execute('create type "S1090"."T" as enum (\'b\')')
        c.execute(
            'create function public.g1090(x "S1090"."T") returns text language plpgsql '
            "as $$ begin raise notice '%', pg_typeof(x); return x::text; end $$"
        )
        c.add_notice_handler(lambda d: seen.append((d.message_primary or "", d.context)))
        try:
            got = c.execute("select public.g1090('b')").fetchone()
        finally:
            c.execute('drop schema "S1090" cascade')
            c.execute("drop function if exists public.g1090")
    assert got == ("b",)
    # The DROP's cascade NOTICE has no CONTEXT.
    assert [x for x in seen if x[1]] == [
        ('"S1090"."T"', 'PL/pgSQL function g1090("S1090"."T") line 1 at RAISE')
    ]


@pytest.mark.backlog_fixed("RP-1234")
def test_a_label_is_fixed_when_create_function_validates_it(dsn: str) -> None:
    """`plpgsql_validator` compiles a function at CREATE FUNCTION, and the
    session keeps that compile, `fn_signature` with it: on PostgreSQL 15.19
    a function made with `s1090` on the search path, then called with the
    path back to `public`, is still labelled `f(ty,integer[],ty[])`. A
    second session, which compiles it at the call, labels it
    `s1090.f(s1090.ty,integer[],s1090.ty[])`. `secantusd-pg` compiled at
    the first call, so the first session got the second's label."""
    contexts: list[str | None] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop schema if exists s1090 cascade")
        c.execute("create schema s1090")
        try:
            c.execute("set search_path = s1090, public")
            c.execute("create type ty as enum ('a')")
            c.execute(
                "create function f(x ty, y int[], z s1090.ty[]) returns int "
                "language plpgsql as $$ begin raise notice 'in'; return 1; end $$"
            )
            c.execute("set search_path = public")
            c.add_notice_handler(lambda d: contexts.append(d.context))
            c.execute("select s1090.f(null, null, null)")
        finally:
            c.execute("reset search_path")
            c.execute("drop schema s1090 cascade")
    assert [x for x in contexts if x] == ["PL/pgSQL function f(ty,integer[],ty[]) line 1 at RAISE"]


# Routines made with `s1234` first on the search path, each called once the
# path is back to `public`, and the CONTEXT label PostgreSQL 15.20 gave the
# call. `plpgsql_compile` caches a compile under `compute_function_hashkey`:
# a call reuses the one `plpgsql_validator` made at CREATE only when its key
# is the validator's -- not for a trigger function (the call's key holds
# the trigger's oid), nor one with a collatable input (the call's input
# collation), nor when `check_function_bodies` was off (no compile).
_VALIDATOR_COMPILES = [
    ("create function f(x ty) returns int", "select s1234.f(null)", "f(ty)"),
    (
        "create function f(x di, y int[], z bigint) returns int",
        "select s1234.f(null, null, 1)",
        "f(di,integer[],bigint)",
    ),
    ("create function f() returns text", "select s1234.f()", "f()"),
    ("create function f(x int, out y int, out z text)", "select * from s1234.f(1)", "f(integer)"),
    ("create procedure f(x ty)", "call s1234.f(null)", "f(ty)"),
    ("create function f(x text) returns int", "select s1234.f('a')", "s1234.f(text)"),
    (
        "create function f(x varchar(10)) returns int",
        "select s1234.f('a')",
        "s1234.f(character varying)",
    ),
    ("create function f(x text[]) returns int", "select s1234.f(null)", "s1234.f(text[])"),
    ("create function f(x dt) returns int", "select s1234.f('a')", "s1234.f(s1234.dt)"),
    (
        "create function f(x anyelement) returns int",
        "select s1234.f('a'::s1234.ty)",
        "s1234.f(anyelement)",
    ),
    (
        "set check_function_bodies = off; create function f(x ty) returns int",
        "select s1234.f(null)",
        "s1234.f(s1234.ty)",
    ),
]


@pytest.mark.backlog_fixed("RP-1234")
@pytest.mark.parametrize(("create", "call", "label"), _VALIDATOR_COMPILES)
def test_a_call_reuses_the_validators_compile_only_under_its_key(
    dsn: str, create: str, call: str, label: str
) -> None:
    """RP-1234 keeps the compile CREATE FUNCTION made; these pin which calls
    find it, as PostgreSQL 15.20's cache key decides."""
    body = (
        "begin raise notice 'in'; end"
        if ("procedure" in create or "out " in create)
        else "begin raise notice 'in'; return 1; end"
    )
    if "returns text" in create:
        body = "begin raise notice 'in'; return 'x'; end"
    contexts: list[str | None] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop schema if exists s1234 cascade")
        c.execute("create schema s1234")
        try:
            c.execute("set search_path = s1234, public")
            c.execute("create type ty as enum ('a')")
            c.execute("create domain di as int")
            c.execute("create domain dt as text")
            *before, head = create.split("; ")
            for s in before:
                c.execute(s)
            c.execute(f"{head} language plpgsql as $$ {body} $$")
            c.execute("reset check_function_bodies")
            c.execute("set search_path = public")
            c.add_notice_handler(lambda d: contexts.append(d.context))
            c.execute(call)
        finally:
            c.execute("reset search_path")
            c.execute("drop schema s1234 cascade")
    assert [x for x in contexts if x] == [f"PL/pgSQL function {label} line 1 at RAISE"]


@pytest.mark.backlog_fixed("RP-1234")
@pytest.mark.parametrize("kind", ["trigger", "event_trigger"])
def test_a_trigger_function_compiles_at_its_first_firing(dsn: str, kind: str) -> None:
    """A trigger function's compile is keyed by the trigger, so the one
    CREATE made is never reused and the firing labels it under the path of
    the moment; an event trigger function's key is the validator's, so the
    CREATE's label stands (PostgreSQL 15.20)."""
    contexts: list[str | None] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop schema if exists s1234 cascade")
        c.execute("drop event trigger if exists e1234")
        c.execute("create schema s1234")
        try:
            c.execute("set search_path = s1234, public")
            c.execute("create table t(a int)")
            body = "return new" if kind == "trigger" else "return"
            c.execute(
                f"create function g() returns {kind} language plpgsql "
                f"as $$ begin raise notice 'in'; {body}; end $$"
            )
            if kind == "trigger":
                c.execute("create trigger tt before insert on t for each row execute function g()")
            else:
                c.execute("create event trigger e1234 on ddl_command_end execute function g()")
            c.execute("set search_path = public")
            c.add_notice_handler(lambda d: contexts.append(d.context))
            if kind == "trigger":
                c.execute("insert into s1234.t values (1)")
            else:
                c.execute("create table s1234.u(a int)")
                c.execute("drop event trigger e1234")
        finally:
            c.execute("reset search_path")
            c.execute("drop event trigger if exists e1234")
            c.execute("drop schema s1234 cascade")
    want = "s1234.g()" if kind == "trigger" else "g()"
    assert [x for x in contexts if x] == [f"PL/pgSQL function {want} line 1 at RAISE"]
