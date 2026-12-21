"""A type of a non-public schema on the path, named bare where the statement
walk did not reach it (RP-1396), and what was found while working it.

Each scenario's statements run in one autocommit connection and clean up
after themselves. An answer is the rows for a query, the command tag for a
statement that returns none, or `(sqlstate, message, position)` for an
error; a notice is `("NOTICE", message)`, before the statement's answer.
The expected answers were measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


def check(server: Any, scenario: list[tuple[str, Any]]) -> None:
    """Each statement's notices and answer are PostgreSQL's."""
    got: list[tuple[str, Any]] = []
    with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
        c.add_notice_handler(
            lambda d: (
                got.append(("NOTICE", d.message_primary))
                if d.severity_nonlocalized == "NOTICE" and "cascades" not in d.message_primary
                else None
            )
        )
        for q, _ in scenario:
            if q == "NOTICE":
                continue
            try:
                cur = c.execute(q)
                got.append((q, cur.fetchall() if cur.description else cur.statusmessage))
            except psycopg.Error as e:
                got.append((q, (e.sqlstate, e.diag.message_primary, e.diag.statement_position)))
    assert got == scenario


SETUP = [
    ("create schema s96x", "CREATE SCHEMA"),
    ("create type public.h96x as enum ('a')", "CREATE TYPE"),
    ("set search_path = s96x", "SET"),
    ("create type e96x as enum ('a')", "CREATE TYPE"),
    ("create table t96x (a int)", "CREATE TABLE"),
    ("insert into t96x values (1)", "INSERT 0 1"),
]
TEARDOWN = [
    ("reset search_path", "RESET"),
    ("drop type public.h96x", "DROP TYPE"),
    ("drop schema s96x cascade", "DROP SCHEMA"),
]


@pytest.mark.backlog_fixed("RP-1396")
def test_path_type_in_every_expression(rust_pg: Any) -> None:
    """A bare type of a schema on the path is found in each expression the
    statement walk did not enter: an ARRAY's elements, FILTER, OVER, an
    aggregate's ORDER BY, IS TRUE, XML arguments, `x IN (subquery)`'s tested
    expression, VALUES, and COLLATE, whose refusal names it bare at the
    clause (each was 42704)."""
    check(
        rust_pg,
        SETUP
        + [
            ("select array[array['a'::e96x]]::text", [("{{a}}",)]),
            ("select array[(select 'a'::e96x)]::text", [("{a}",)]),
            ("select 'a'::e96x = any(array['a'::e96x])", [(True,)]),
            ("select count(*) filter (where 'a'::e96x is not null) from t96x", [(1,)]),
            ("select sum(1) over (partition by 'a'::e96x) from t96x", [(1,)]),
            ("select string_agg('x', ',' order by 'a'::e96x) from t96x", [("x",)]),
            ("select ('a'::e96x is not null) is true", [(True,)]),
            ("select xmlelement(name x, 'a'::e96x)::text", [("<x>a</x>",)]),
            ("select 'a'::e96x in (select 'a'::e96x)", [(True,)]),
            ("values ('a'::e96x)", [("a",)]),
            ("select * from (values ('a'::e96x)) v", [("a",)]),
            (
                "select 'a'::e96x collate \"C\" is null",
                ("42804", "collations are not supported by type e96x", "18"),
            ),
        ]
        + TEARDOWN,
    )


@pytest.mark.backlog_fixed("RP-1396")
def test_path_type_in_routine_signatures(rust_pg: Any) -> None:
    """A routine's signature finds a bare type of a schema on the path in
    every statement that names one (each was 42883), and a `public` type the
    path does not reach is 42704 with no position, or under DROP's IF EXISTS
    its notice."""
    check(
        rust_pg,
        SETUP
        + [
            (
                "create function f96x(e96x) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("alter function f96x(e96x) immutable", "ALTER FUNCTION"),
            ("alter function f96x(e96x) owner to postgres", "ALTER FUNCTION"),
            ("grant execute on function f96x(e96x) to public", "GRANT"),
            ("revoke execute on function f96x(e96x) from public", "REVOKE"),
            ("comment on function f96x(e96x) is 'c'", "COMMENT"),
            ("alter function f96x(e96x) set schema public", "ALTER FUNCTION"),
            ("alter function public.f96x(e96x) set schema s96x", "ALTER FUNCTION"),
            ("alter function f96x(e96x) rename to g96x", "ALTER FUNCTION"),
            (
                "drop function g96x(e96x[])",
                ("42883", "function g96x(e96x[]) does not exist", None),
            ),
            ("NOTICE", "function g96x(e96x[]) does not exist, skipping"),
            ("drop function if exists g96x(e96x[])", "DROP FUNCTION"),
            ("drop function g96x(e96x)", "DROP FUNCTION"),
            (
                "create function f96x(e96x[]) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("drop function f96x(s96x.e96x[])", "DROP FUNCTION"),
            ("drop function f96x(h96x)", ("42704", 'type "h96x" does not exist', None)),
            ("alter function f96x(h96x) immutable", ("42704", 'type "h96x" does not exist', None)),
            (
                "comment on function f96x(h96x) is 'x'",
                ("42704", 'type "h96x" does not exist', None),
            ),
            ("NOTICE", 'type "h96x" does not exist, skipping'),
            ("drop function if exists f96x(h96x)", "DROP FUNCTION"),
            (
                "drop function f96x(nosuch96x)",
                ("42704", 'type "nosuch96x" does not exist', None),
            ),
        ]
        + TEARDOWN,
    )


@pytest.mark.backlog_fixed("RP-1927")
def test_path_type_in_operator_and_aggregate(rust_pg: Any) -> None:
    """CREATE OPERATOR and CREATE AGGREGATE found a bare type of a schema on
    the path, as did DROP OPERATOR and DROP AGGREGATE, whose IF EXISTS named a
    `public` type the path did not reach as the type that was missing."""
    check(
        rust_pg,
        SETUP
        + [
            (
                "create function eq96x(e96x, e96x) returns bool language sql as 'select true'",
                "CREATE FUNCTION",
            ),
            (
                "create operator ### (leftarg = e96x, rightarg = e96x, function = eq96x)",
                "CREATE OPERATOR",
            ),
            ("select 'a'::e96x ### 'a'::e96x", [(True,)]),
            ("drop operator ### (e96x, e96x)", "DROP OPERATOR"),
            ("NOTICE", 'type "h96x" does not exist, skipping'),
            ("drop operator if exists ### (h96x, h96x)", "DROP OPERATOR"),
            (
                "create function sf96x(int, e96x) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("create aggregate ag96x(e96x) (sfunc = sf96x, stype = int)", "CREATE AGGREGATE"),
            ("select ag96x('a'::e96x)", [(1,)]),
            ("drop aggregate ag96x(e96x)", "DROP AGGREGATE"),
            ("NOTICE", 'type "h96x" does not exist, skipping'),
            ("drop aggregate if exists ag96x(h96x)", "DROP AGGREGATE"),
        ]
        + TEARDOWN,
    )


@pytest.mark.backlog_fixed("RP-1928")
def test_create_operator_checks_the_function_signature(rust_pg: Any) -> None:
    """CREATE OPERATOR looks its FUNCTION up by the operand types, so a
    function over other types was 42883 (it had been made)."""
    check(
        rust_pg,
        [
            (
                "create operator #-# (leftarg = text, rightarg = text, function = int4eq)",
                ("42883", "function int4eq(text, text) does not exist", None),
            ),
        ],
    )


@pytest.mark.backlog_fixed("RP-1929")
def test_public_type_off_the_path_prints_qualified(rust_pg: Any) -> None:
    """`format_type_be` qualified a `public` type when `public` was off the
    path, as DROP FUNCTION's 42883 names it."""
    check(
        rust_pg,
        SETUP
        + [
            (
                "drop function f96x(public.h96x)",
                ("42883", "function f96x(public.h96x) does not exist", None),
            ),
        ]
        + TEARDOWN,
    )
