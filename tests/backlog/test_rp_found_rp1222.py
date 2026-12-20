"""`pg_catalog` as the creation namespace (RP-1222) and what was found
while working it: RP-1404..RP-1407, fixed with it, and the gap tests of
RP-1394..RP-1403 (RP-1394, RP-1396..RP-1398, RP-1402 and RP-1403 since
fixed), and RP-1957 and RP-1958, found and fixed with RP-1403.

Each scenario's statements run in one autocommit connection and clean up
after themselves. An answer is the rows for a query, the command tag for a
statement that returns none, or `(sqlstate, message, position)` for an
error. The expected answers were measured on a private PostgreSQL 15.20
cluster.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


def check(server: Any, scenario: list[tuple[str, Any]]) -> None:
    """Each statement's answer is PostgreSQL's."""
    got: list[tuple[str, Any]] = []
    with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
        for q, _ in scenario:
            try:
                cur = c.execute(q)
                got.append((q, cur.fetchall() if cur.description else cur.statusmessage))
            except psycopg.Error as e:
                got.append((q, (e.sqlstate, e.diag.message_primary, e.diag.statement_position)))
    assert got == scenario


@pytest.mark.backlog_fixed("RP-1222")
def test_unqualified_types_land_in_pg_catalog(rust_pg: Any) -> None:
    """Each kind of type made unqualified under `pg_catalog, public` is made in
    `pg_catalog`, and its bare name finds it on every path (each went to `public`)."""
    check(
        rust_pg,
        [
            ("set search_path = pg_catalog, public", "SET"),
            ("create type e22x as enum ('a')", "CREATE TYPE"),
            ("create domain d22x as int check (value > 0)", "CREATE DOMAIN"),
            ("create type r22x as range (subtype = int4)", "CREATE TYPE"),
            ("create type sh22x", "CREATE TYPE"),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'e22x'",
                [("pg_catalog",)],
            ),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'd22x'",
                [("pg_catalog",)],
            ),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'r22x'",
                [("pg_catalog",)],
            ),
            (
                "select typnamespace::regnamespace::text from pg_type"
                " where typname = 'r22x_multirange'",
                [("pg_catalog",)],
            ),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'sh22x'",
                [("pg_catalog",)],
            ),
            ("reset search_path", "RESET"),
            ("select 'a'::e22x, pg_typeof('a'::e22x)::text", [("a", "e22x")]),
            (
                "select (-1)::d22x",
                ("23514", 'value for domain d22x violates check constraint "d22x_check"', None),
            ),
            ("select '[1,2)'::r22x::text", [("[1,2)",)]),
            ("create table public.t22x (a e22x, b d22x)", "CREATE TABLE"),
            ("insert into public.t22x values ('a', 1)", "INSERT 0 1"),
            ("select a, b from public.t22x", [("a", 1)]),
            ("drop table public.t22x", "DROP TABLE"),
            ("alter type e22x add value 'b'", "ALTER TYPE"),
            ("select enum_range(null::e22x)::text", [("{a,b}",)]),
            ("drop type e22x", "DROP TYPE"),
            ("drop domain d22x", "DROP DOMAIN"),
            ("drop type r22x", "DROP TYPE"),
            ("drop type sh22x", "DROP TYPE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1222")
def test_unqualified_function_lands_in_pg_catalog(rust_pg: Any) -> None:
    """So is a function, found bare and qualified (it went to `public`)."""
    check(
        rust_pg,
        [
            ("set search_path = pg_catalog, public", "SET"),
            ("create function f22x() returns int language sql as 'select 1'", "CREATE FUNCTION"),
            (
                "select pronamespace::regnamespace::text from pg_proc where proname = 'f22x'",
                [("pg_catalog",)],
            ),
            ("select f22x()", [(1,)]),
            ("reset search_path", "RESET"),
            ("select f22x()", [(1,)]),
            ("select pg_catalog.f22x()", [(1,)]),
            ("select 'f22x'::regproc::text", [("f22x",)]),
            ("drop function pg_catalog.f22x()", "DROP FUNCTION"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1222")
def test_unqualified_relation_refused_in_pg_catalog(rust_pg: Any) -> None:
    """No relation is made there: 42501 once its name is free, a serial or identity column's
    sequence named first; a temporary one is not refused (each was made in `public`)."""
    check(
        rust_pg,
        [
            ("set search_path = pg_catalog, public", "SET"),
            (
                "create table t22x (a int)",
                ("42501", 'permission denied to create "pg_catalog.t22x"', None),
            ),
            (
                "create table if not exists t22x (a int)",
                ("42501", 'permission denied to create "pg_catalog.t22x"', None),
            ),
            (
                "create table t22x as select 1 a",
                ("42501", 'permission denied to create "pg_catalog.t22x"', None),
            ),
            (
                "create view v22x as select 1 a",
                ("42501", 'permission denied to create "pg_catalog.v22x"', None),
            ),
            (
                "create materialized view m22x as select 1 a",
                ("42501", 'permission denied to create "pg_catalog.m22x"', None),
            ),
            (
                "create sequence q22x",
                ("42501", 'permission denied to create "pg_catalog.q22x"', None),
            ),
            (
                "create type c22x as (a int)",
                ("42501", 'permission denied to create "pg_catalog.c22x"', None),
            ),
            (
                "create table t22x (a serial)",
                ("42501", 'permission denied to create "pg_catalog.t22x_a_seq"', None),
            ),
            (
                "create table t22x (a int generated always as identity)",
                ("42501", 'permission denied to create "pg_catalog.t22x_a_seq"', None),
            ),
            (
                "create table pg_class (a int)",
                ("42P07", 'relation "pg_class" already exists', None),
            ),
            ("create table if not exists pg_class (a int)", "CREATE TABLE"),
            ("create table int4 (a int)", ("42710", 'type "int4" already exists', None)),
            ("create temp table t22x (a int)", "CREATE TABLE"),
            ("drop table t22x", "DROP TABLE"),
            ("select count(*) from pg_class where relname like '_22x%'", [(0,)]),
        ],
    )


@pytest.mark.backlog_fixed("RP-1222")
def test_only_an_explicit_pg_catalog_counts(rust_pg: Any) -> None:
    """`pg_catalog` counts only where the path names it, and after an earlier schema only
    once that is gone."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("set search_path = s22x, pg_catalog", "SET"),
            ("create type e22x as enum ('a')", "CREATE TYPE"),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'e22x'",
                [("s22x",)],
            ),
            ("drop schema s22x cascade", "DROP SCHEMA"),
            ("create domain d22x as int", "CREATE DOMAIN"),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'd22x'",
                [("pg_catalog",)],
            ),
            ("drop domain d22x", "DROP DOMAIN"),
            ("set search_path = ''", "SET"),
            (
                "create type e22x as enum ('a')",
                ("3F000", "no schema has been selected to create in", None),
            ),
        ],
    )


@pytest.mark.backlog_fixed("RP-1222")
def test_role_needs_create_on_pg_catalog(rust_pg: Any) -> None:
    """A role needs CREATE on `pg_catalog`, the schema it would create in (`public` was
    asked)."""
    check(
        rust_pg,
        [
            ("create role r22x", "CREATE ROLE"),
            ("set role r22x", "SET"),
            ("set search_path = pg_catalog, public", "SET"),
            (
                "create type e22x as enum ('a')",
                ("42501", "permission denied for schema pg_catalog", None),
            ),
            (
                "create function f22x() returns int language sql as 'select 1'",
                ("42501", "permission denied for schema pg_catalog", None),
            ),
            ("reset role", "RESET"),
            ("drop role r22x", "DROP ROLE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1222")
def test_builtin_type_names_are_taken(rust_pg: Any) -> None:
    """A built-in type's name, a catalog's row type included, is taken in `pg_catalog` (each
    was made)."""
    check(
        rust_pg,
        [
            ("set search_path = pg_catalog, public", "SET"),
            ("create type int4 as enum ('a')", ("42710", 'type "int4" already exists', None)),
            ("create domain text as int", ("42710", 'type "text" already exists', None)),
            (
                "create type pg_class as enum ('a')",
                ("42710", 'type "pg_class" already exists', None),
            ),
            (
                "create type pg_catalog.int4range as range (subtype = int4)",
                ("42710", 'type "int4range" already exists', None),
            ),
        ],
    )


@pytest.mark.backlog_fixed("RP-1404")
def test_qualified_objects_are_found(rust_pg: Any) -> None:
    """A type or function made as `pg_catalog.x` was found by no name, and a relation was
    made in `public`."""
    check(
        rust_pg,
        [
            ("create type pg_catalog.e22x as enum ('a')", "CREATE TYPE"),
            ("create type public.e22x as enum ('p')", "CREATE TYPE"),
            ("select 'a'::e22x::text", [("a",)]),
            ("select 'a'::pg_catalog.e22x::text", [("a",)]),
            (
                "select 'e22x'::regtype::text, 'public.e22x'::regtype::text",
                [("e22x", "public.e22x")],
            ),
            ("set search_path = public, pg_catalog", "SET"),
            ("select 'p'::e22x::text", [("p",)]),
            ("reset search_path", "RESET"),
            ("drop type pg_catalog.e22x", "DROP TYPE"),
            ("select 'p'::e22x::text", [("p",)]),
            ("drop type public.e22x", "DROP TYPE"),
            (
                "create function pg_catalog.f22x(int) returns int language sql as 'select $1 + 1'",
                "CREATE FUNCTION",
            ),
            (
                "create function public.f22x(int) returns int language sql as 'select $1 + 100'",
                "CREATE FUNCTION",
            ),
            ("select f22x(1), public.f22x(1)", [(2, 101)]),
            ("set search_path = public, pg_catalog", "SET"),
            ("select f22x(1)", [(101,)]),
            ("reset search_path", "RESET"),
            ("drop function pg_catalog.f22x(int)", "DROP FUNCTION"),
            ("drop function public.f22x(int)", "DROP FUNCTION"),
            (
                "create table pg_catalog.t22x (a int)",
                ("42501", 'permission denied to create "pg_catalog.t22x"', None),
            ),
            (
                "create view pg_catalog.v22x as select 1 a",
                ("42501", 'permission denied to create "pg_catalog.v22x"', None),
            ),
            (
                "create sequence pg_catalog.q22x",
                ("42501", 'permission denied to create "pg_catalog.q22x"', None),
            ),
            (
                "create type pg_catalog.c22x as (a int)",
                ("42501", 'permission denied to create "pg_catalog.c22x"', None),
            ),
        ],
    )


@pytest.mark.backlog_fixed("RP-1405")
def test_select_into_follows_the_path(rust_pg: Any) -> None:
    """`SELECT ... INTO` made its table in `public`, whatever the path, the schema it named
    or TEMP."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("set search_path = s22x, public", "SET"),
            ("select 1 a into i22x", "SELECT 1"),
            (
                "select relnamespace::regnamespace::text from pg_class where relname = 'i22x'",
                [("s22x",)],
            ),
            ("select 1 a into public.j22x", "SELECT 1"),
            (
                "select relnamespace::regnamespace::text from pg_class where relname = 'j22x'",
                [("public",)],
            ),
            ("select 1 a into s22x.k22x", "SELECT 1"),
            (
                "select relnamespace::regnamespace::text from pg_class where relname = 'k22x'",
                [("s22x",)],
            ),
            ("select 1 a into temp l22x", "SELECT 1"),
            ("select relpersistence::text from pg_class where relname = 'l22x'", [("t",)]),
            ("select 1 a into i22x", ("42P07", 'relation "i22x" already exists', None)),
            ("drop table l22x", "DROP TABLE"),
            ("drop table public.j22x", "DROP TABLE"),
            ("drop schema s22x cascade", "DROP SCHEMA"),
            ("set search_path = pg_catalog", "SET"),
            (
                "select 1 a into i22x",
                ("42501", 'permission denied to create "pg_catalog.i22x"', None),
            ),
            (
                "with q as (select 1 a) select * into i22x from q",
                ("42501", 'permission denied to create "pg_catalog.i22x"', None),
            ),
        ],
    )


@pytest.mark.backlog_fixed("RP-1406")
def test_current_schema_follows_the_path(rust_pg: Any) -> None:
    """`current_schema` was always `public`."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("set search_path = s22x, public", "SET"),
            ("select current_schema(), current_schema", [("s22x", "s22x")]),
            ("set search_path = pg_catalog", "SET"),
            ("select current_schema(), current_schema", [("pg_catalog", "pg_catalog")]),
            ("set search_path = ''", "SET"),
            ("select current_schema() is null, current_schema is null", [(True, True)]),
            ("set search_path = nosuch22x, public", "SET"),
            ("select current_schema()", [("public",)]),
            ("reset search_path", "RESET"),
            ("drop schema s22x", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1407")
def test_enum_input_error_names_a_visible_type_bare(rust_pg: Any) -> None:
    """An enum's 22P02 named a type the path reaches with its schema."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("create type s22x.e22x as enum ('a')", "CREATE TYPE"),
            ("create table s22x.t22x (a s22x.e22x)", "CREATE TABLE"),
            (
                "select 'z'::s22x.e22x",
                ("22P02", 'invalid input value for enum s22x.e22x: "z"', "8"),
            ),
            ("set search_path = s22x", "SET"),
            ("select 'z'::e22x", ("22P02", 'invalid input value for enum e22x: "z"', "8")),
            (
                "insert into t22x values ('z')",
                ("22P02", 'invalid input value for enum e22x: "z"', "26"),
            ),
            ("reset search_path", "RESET"),
            ("drop schema s22x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1394")
def test_information_schema_is_creation_namespace(rust_pg: Any) -> None:
    """An `information_schema` written first on the path was where an unqualified CREATE
    landed: a type, a domain, a table (each was 3F000), and a table took no name one of
    the schema's own views has."""
    check(
        rust_pg,
        [
            ("set search_path = information_schema", "SET"),
            ("create type e22x as enum ('a')", "CREATE TYPE"),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'e22x'",
                [("information_schema",)],
            ),
            ("create domain d22x as int check (value > 0)", "CREATE DOMAIN"),
            (
                "select typnamespace::regnamespace::text from pg_type where typname = 'd22x'",
                [("information_schema",)],
            ),
            (
                "select (-1)::d22x",
                ("23514", 'value for domain d22x violates check constraint "d22x_check"', None),
            ),
            ("create table t22x (a int)", "CREATE TABLE"),
            (
                "select relnamespace::regnamespace::text from pg_class where relname = 't22x'",
                [("information_schema",)],
            ),
            ("insert into t22x values (1)", "INSERT 0 1"),
            ("select * from t22x", [(1,)]),
            (
                "select table_schema, table_name from information_schema.tables"
                " where table_name = 't22x'",
                [("information_schema", "t22x")],
            ),
            ("create view v22x as select 2 as y", "CREATE VIEW"),
            ("select * from v22x", [(2,)]),
            ("create sequence q22x", "CREATE SEQUENCE"),
            ("select nextval('q22x')", [(1,)]),
            ("create table tables (a int)", ("42P07", 'relation "tables" already exists', None)),
            ("reset search_path", "RESET"),
            ("select * from information_schema.t22x", [(1,)]),
            ("select 'a'::information_schema.e22x", [("a",)]),
            ("drop sequence information_schema.q22x", "DROP SEQUENCE"),
            ("drop view information_schema.v22x", "DROP VIEW"),
            ("drop table information_schema.t22x", "DROP TABLE"),
            ("drop domain information_schema.d22x", "DROP DOMAIN"),
            ("drop type if exists information_schema.e22x", "DROP TYPE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1395")
def test_non_superuser_reads_bare_catalog(rust_pg: Any) -> None:
    """A role that is not a superuser read a system catalog by its bare name
    (it was 42501: PostgreSQL's initdb grants PUBLIC SELECT on it)."""
    check(
        rust_pg,
        [
            ("create role r22x", "CREATE ROLE"),
            ("set role r22x", "SET"),
            ("select count(*) > 0 from pg_class", [(True,)]),
            ("select count(*) > 0 from pg_type", [(True,)]),
            ("reset role", "RESET"),
            ("drop role r22x", "DROP ROLE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1395")
def test_revoked_catalog_select(rust_pg: Any) -> None:
    """A REVOKE of PUBLIC's SELECT on a catalog takes it away by either name, and
    a GRANT to a role gives it back to that role; the other catalogs keep it."""
    check(
        rust_pg,
        [
            ("create role r22y", "CREATE ROLE"),
            ("revoke select on pg_class from public", "REVOKE"),
            ("set role r22y", "SET"),
            (
                "select count(*) > 0 from pg_class",
                ("42501", "permission denied for table pg_class", None),
            ),
            (
                "select count(*) > 0 from pg_catalog.pg_class",
                ("42501", "permission denied for table pg_class", None),
            ),
            ("select count(*) > 0 from pg_type", [(True,)]),
            ("select count(*) >= 0 from pg_settings", [(True,)]),
            (
                "select count(*) >= 0 from pg_authid",
                ("42501", "permission denied for table pg_authid", None),
            ),
            (
                "insert into pg_class(relname) values ('x')",
                ("42501", "permission denied for table pg_class", None),
            ),
            ("reset role", "RESET"),
            ("grant select on pg_class to r22y", "GRANT"),
            ("set role r22y", "SET"),
            ("select count(*) > 0 from pg_class", [(True,)]),
            ("reset role", "RESET"),
            ("revoke select on pg_class from r22y", "REVOKE"),
            ("grant select on pg_class to public", "GRANT"),
            ("set role r22y", "SET"),
            ("select count(*) > 0 from pg_class", [(True,)]),
            ("reset role", "RESET"),
            ("drop role r22y", "DROP ROLE"),
        ],
    )


def _login_answers(server: Any, user: str, statements: list[str]) -> list[tuple[str, Any]]:
    """Each statement's answer in a session logged in as `user` (password `pw`)."""
    got: list[tuple[str, Any]] = []
    dsn = f"host=127.0.0.1 port={server.port} user={user} password=pw dbname=postgres"
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in statements:
            try:
                cur = c.execute(q)
                got.append((q, cur.fetchall() if cur.description else cur.statusmessage))
            except psycopg.Error as e:
                got.append((q, (e.sqlstate, e.diag.message_primary, e.diag.statement_position)))
    return got


@pytest.mark.backlog_fixed("RP-1921")
def test_login_role_does_not_own_catalogs(rust_pg: Any) -> None:
    """A role that is not a superuser, logged in as itself, may read a catalog
    but not write one: the catalogs are the bootstrap superuser's (the login
    role was taken for their owner, and its DELETE and UPDATE ran)."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop role if exists l22z")
        c.execute("create role l22z login password 'pw'")
    try:
        assert _login_answers(
            rust_pg,
            "l22z",
            [
                "select count(*) > 0 from pg_class",
                "delete from pg_type where false",
                "update pg_namespace set nspname = nspname where false",
                "select count(*) >= 0 from pg_authid",
            ],
        ) == [
            ("select count(*) > 0 from pg_class", [(True,)]),
            (
                "delete from pg_type where false",
                ("42501", "permission denied for table pg_type", None),
            ),
            (
                "update pg_namespace set nspname = nspname where false",
                ("42501", "permission denied for table pg_namespace", None),
            ),
            (
                "select count(*) >= 0 from pg_authid",
                ("42501", "permission denied for table pg_authid", None),
            ),
        ]
    finally:
        with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
            c.execute("drop role l22z")


@pytest.mark.backlog_fixed("RP-1923")
def test_has_table_privilege_on_catalog(rust_pg: Any) -> None:
    """`has_table_privilege` on a system catalog answered from its ACL (it was
    true for any role and privilege): PUBLIC's
    SELECT on `pg_class`, none on `pg_authid`, no INSERT anywhere, and nothing
    on `pg_class` once PUBLIC's SELECT is revoked."""
    check(
        rust_pg,
        [
            ("create role r22w", "CREATE ROLE"),
            ("set role r22w", "SET"),
            (
                "select has_table_privilege('pg_class', 'select'),"
                " has_table_privilege('pg_authid', 'select'),"
                " has_table_privilege('pg_class', 'insert')",
                [(True, False, False)],
            ),
            ("reset role", "RESET"),
            ("revoke select on pg_class from public", "REVOKE"),
            ("set role r22w", "SET"),
            ("select has_table_privilege('pg_class', 'select')", [(False,)]),
            ("reset role", "RESET"),
            ("grant select on pg_class to public", "GRANT"),
            ("drop role r22w", "DROP ROLE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1396")
def test_path_type_in_array_and_signature(rust_pg: Any) -> None:
    """A type of a non-public path was found in `ARRAY[...]` and in a DROP FUNCTION's
    signature (42704 and 42883)."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("set search_path = s22x", "SET"),
            ("create type e22x as enum ('a')", "CREATE TYPE"),
            ("select array['a'::e22x]::text", [("{a}",)]),
            (
                "create function f22x(e22x) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("drop function f22x(e22x)", "DROP FUNCTION"),
            ("reset search_path", "RESET"),
            ("drop schema s22x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1397")
def test_range_constructor_on_the_path(rust_pg: Any) -> None:
    """A range type of a non-public path had its constructor by its bare name
    (it was 42883): a bare constructor call is looked up on the routine search
    path, a multirange's in its range's schema, and among two schemas' ranges
    of one name by the arguments' types."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("create schema o22x", "CREATE SCHEMA"),
            ("set search_path = s22x", "SET"),
            ("create type r22x as range (subtype = int4)", "CREATE TYPE"),
            ("select r22x(1, 2)::text", [("[1,2)",)]),
            ("select r22x(1, 2, '[]')::text", [("[1,2]",)]),
            ("select r22x_multirange(r22x(1, 3))::text", [("{[1,3)}",)]),
            (
                "create type q22x as range (subtype = int4, multirange_type_name = o22x.m22x)",
                "CREATE TYPE",
            ),
            ("set search_path = s22x, o22x", "SET"),
            ("select m22x()::text", [("{}",)]),
            (
                "select o22x.m22x()::text",
                ("42883", "function o22x.m22x() does not exist", "8"),
            ),
            ("reset search_path", "RESET"),
            (
                "select r22x(1, 2)::text",
                ("42883", "function r22x(integer, integer) does not exist", "8"),
            ),
            ("create type p22x as range (subtype = int4)", "CREATE TYPE"),
            ("create type s22x.p22x as range (subtype = int8)", "CREATE TYPE"),
            ("set search_path = s22x, public", "SET"),
            ("select pg_typeof(p22x(1, 2))::text", [("public.p22x",)]),
            ("set search_path = s22x", "SET"),
            ("select p22x(1, 2)::text", [("[1,2)",)]),
            ("reset search_path", "RESET"),
            ("drop type p22x", "DROP TYPE"),
            ("drop schema s22x cascade", "DROP SCHEMA"),
            ("drop schema o22x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1398")
def test_function_arguments_print_visible_type_bare(rust_pg: Any) -> None:
    """`pg_get_function_arguments` printed a type the path reaches bare (it was
    qualified)."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("set search_path = s22x", "SET"),
            ("create type e22x as enum ('a')", "CREATE TYPE"),
            (
                "create function f22x(e22x) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("select pg_get_function_arguments('f22x'::regproc)", [("e22x",)]),
            ("reset search_path", "RESET"),
            ("drop schema s22x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1399")
def test_comment_on_a_schema_type_is_read_back(rust_pg: Any) -> None:
    """A comment on a type outside `public` was not read back (NULL)."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("create type s22x.e22x as enum ('a')", "CREATE TYPE"),
            ("comment on type s22x.e22x is 'hi'", "COMMENT"),
            ("select obj_description('s22x.e22x'::regtype, 'pg_type')", [("hi",)]),
            ("drop schema s22x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1400")
def test_shell_regtype_on_the_path(rust_pg: Any) -> None:
    """`regtype` of a shell type on a non-public path said it did not exist;
    it is only a shell."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("set search_path = s22x", "SET"),
            ("create type sh22x", "CREATE TYPE"),
            ("select 'sh22x'::regtype::text", ("42704", 'type "sh22x" is only a shell', "8")),
            ("reset search_path", "RESET"),
            ("drop schema s22x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1944")
def test_shell_regtype_as_parse_type_string_finds_it(rust_pg: Any) -> None:
    """`regtype` of a shell named the type as stored and found it off the
    path and as an array. `parseTypeString` names it as written
    (`public.sh`), does not find a `public` shell with `public` off the
    path, and finds no array of a shell: each was `type "sh" is only a
    shell`."""
    check(
        rust_pg,
        [
            ("create schema s22y", "CREATE SCHEMA"),
            ("create type public.sh22y", "CREATE TYPE"),
            ('create type s22y."Qs22y"', "CREATE TYPE"),
            ("select 'sh22y[]'::regtype::text", ("42704", 'type "sh22y[]" does not exist', "8")),
            (
                "select 'public.sh22y[]'::regtype::text",
                ("42704", 'type "public.sh22y[]" does not exist', "8"),
            ),
            ("set search_path = s22y", "SET"),
            ("select 'sh22y'::regtype::text", ("42704", 'type "sh22y" does not exist', "8")),
            (
                "select 'public.sh22y'::regtype::text",
                ("42704", 'type "public.sh22y" is only a shell', "8"),
            ),
            ("""select '"Qs22y"'::regtype::text""", ("42704", 'type "Qs22y" is only a shell', "8")),
            (
                """select '"Qs22y"[]'::regtype::text""",
                ("42704", 'type "Qs22y[]" does not exist', "8"),
            ),
            ("set search_path = s22y, public", "SET"),
            ("select 'sh22y'::regtype::text", ("42704", 'type "sh22y" is only a shell', "8")),
            ("reset search_path", "RESET"),
            ("drop schema s22y cascade", "DROP SCHEMA"),
            ("drop type sh22y", "DROP TYPE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1945")
def test_drop_cascade_detail_quotes_names(rust_pg: Any) -> None:
    """DROP SCHEMA ... CASCADE named its dependents unquoted
    (`type s22z.Qy`, `table s22z.T`). PostgreSQL's `getObjectDescription`
    quotes each part as an identifier needs (`quote_qualified_identifier`):
    `type s22z."Qy"`, `table s22z."T"`."""
    notices: list[str] = []
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.add_notice_handler(
            lambda d: notices.append(f"{d.message_primary}\n{d.message_detail or ''}")
        )
        c.execute("create schema s22z")
        c.execute('create type s22z."Qy"')
        c.execute('create table s22z."T" (a int)')
        c.execute("drop schema s22z cascade")
    assert notices == [
        'drop cascades to 2 other objects\ndrop cascades to type s22z."Qy"\n'
        'drop cascades to table s22z."T"'
    ]


@pytest.mark.backlog_fixed("RP-1401")
def test_regprocedure_on_the_path(rust_pg: Any) -> None:
    """`regprocedure` found a function of a non-public path (42883)."""
    check(
        rust_pg,
        [
            ("create schema s22x", "CREATE SCHEMA"),
            ("set search_path = s22x", "SET"),
            ("create function f22x(int) returns int language sql as 'select 1'", "CREATE FUNCTION"),
            ("select 'f22x(int)'::regprocedure::text", [("f22x(integer)",)]),
            ("reset search_path", "RESET"),
            ("drop schema s22x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1401")
def test_regprocedure_walks_the_path(rust_pg: Any) -> None:
    """`regprocedurein` and `regprocedureout` follow the search path as
    `FuncnameGetCandidates` and `FunctionIsVisible` do: a bare name finds
    the first schema holding the signature, a qualified one looks only in
    its schema (which must exist), and a function prints bare only when
    its bare name finds it. (A bare name found `public`'s off the path, a
    qualified one any schema's built-in, and every `public` function
    printed bare.)"""
    check(
        rust_pg,
        [
            ("create schema s22y", "CREATE SCHEMA"),
            ("create schema s22z", "CREATE SCHEMA"),
            (
                "create function public.h22y(int) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            (
                "create function s22y.h22y(int) returns int language sql as 'select 2'",
                "CREATE FUNCTION",
            ),
            (
                "create function s22y.g22y(int) returns int language sql as 'select 3'",
                "CREATE FUNCTION",
            ),
            (
                "create function s22z.g22y(int) returns int language sql as 'select 4'",
                "CREATE FUNCTION",
            ),
            ("set search_path = s22y", "SET"),
            (
                "select 'g22y(int)'::regprocedure = 's22y.g22y(int)'::regprocedure",
                [(True,)],
            ),
            (
                "select 'public.h22y(int)'::regprocedure::text,"
                " 's22y.h22y(int)'::regprocedure::text, 's22z.g22y(int)'::regprocedure::text",
                [("public.h22y(integer)", "h22y(integer)", "s22z.g22y(integer)")],
            ),
            (
                "select 'nosuch22y.abs(int)'::regprocedure",
                ("3F000", 'schema "nosuch22y" does not exist', "8"),
            ),
            (
                "select 's22y.abs(int)'::regprocedure",
                ("42883", 'function "s22y.abs(int)" does not exist', "8"),
            ),
            ("select 'pg_catalog.abs(int)'::regprocedure::text", [("abs(integer)",)]),
            ("select 'postgres.s22y.g22y(int)'::regprocedure::text", [("g22y(integer)",)]),
            (
                "select 'other22y.s22y.g22y(int)'::regprocedure",
                ("0A000", "cross-database references are not implemented: other22y.s22y.g22y", "8"),
            ),
            ("select to_regprocedure('nosuch22y.abs(int)')", [(None,)]),
            ("select to_regprocedure('s22z.g22y(int)')::text", [("s22z.g22y(integer)",)]),
            ("set search_path = public, s22y", "SET"),
            (
                "select 'public.h22y(int)'::regprocedure::text,"
                " 's22y.h22y(int)'::regprocedure::text",
                [("h22y(integer)", "s22y.h22y(integer)")],
            ),
            ("set search_path = s22z, s22y", "SET"),
            (
                "select 'g22y(int)'::regprocedure = 's22z.g22y(int)'::regprocedure",
                [(True,)],
            ),
            ("select 'h22y(int)'::regprocedure::text", [("h22y(integer)",)]),
            ("select 'public.h22y(int)'::regprocedure::text", [("public.h22y(integer)",)]),
            ("reset search_path", "RESET"),
            ("drop schema s22y cascade", "DROP SCHEMA"),
            ("drop schema s22z cascade", "DROP SCHEMA"),
            ("drop function public.h22y(int)", "DROP FUNCTION"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1402")
def test_schema_create_refusal_is_positioned(rust_pg: Any) -> None:
    """CREATE TABLE's 42501 for its schema is at the relation's name (it was
    unpositioned)."""
    check(
        rust_pg,
        [
            ("create role r22x", "CREATE ROLE"),
            ("create schema s22x", "CREATE SCHEMA"),
            ("set role r22x", "SET"),
            (
                "create table s22x.t22x (a int)",
                ("42501", "permission denied for schema s22x", "14"),
            ),
            ("reset role", "RESET"),
            ("drop schema s22x", "DROP SCHEMA"),
            ("drop role r22x", "DROP ROLE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1402")
def test_schema_create_refusal_positions_only_create_table(rust_pg: Any) -> None:
    """Every form of CREATE TABLE, qualified or not, is positioned at its
    relation name; CREATE TABLE AS, SELECT INTO, a view, a sequence and a
    composite type check their schema with no location (15.20)."""
    check(
        rust_pg,
        [
            ("create role r22w", "CREATE ROLE"),
            ("create schema s22w", "CREATE SCHEMA"),
            ("grant usage on schema s22w to r22w", "GRANT"),
            ("set role r22w", "SET"),
            (
                "create   unlogged table   s22w.t (a int)",
                ("42501", "permission denied for schema s22w", "27"),
            ),
            (
                "create table if not exists s22w.t (a int)",
                ("42501", "permission denied for schema s22w", "28"),
            ),
            (
                "create table s22w.t as select 1 a",
                ("42501", "permission denied for schema s22w", None),
            ),
            (
                "select 1 a into s22w.t",
                ("42501", "permission denied for schema s22w", None),
            ),
            (
                "create view s22w.v as select 1 a",
                ("42501", "permission denied for schema s22w", None),
            ),
            ("create sequence s22w.q", ("42501", "permission denied for schema s22w", None)),
            (
                "create type s22w.c as (a int)",
                ("42501", "permission denied for schema s22w", None),
            ),
            ("set search_path = s22w", "SET"),
            ("create table t (a int)", ("42501", "permission denied for schema s22w", "14")),
            ("reset search_path", "RESET"),
            ("reset role", "RESET"),
            ("drop schema s22w", "DROP SCHEMA"),
            ("drop role r22w", "DROP ROLE"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1403")
def test_pg_catalog_call_does_not_reach_public(rust_pg: Any) -> None:
    """A call qualified with `pg_catalog` no longer reached a function of
    `public` (`schemas::routine_name` dropped the qualifier)."""
    check(
        rust_pg,
        [
            (
                "create function public.f22x() returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            (
                "select pg_catalog.f22x()",
                ("42883", "function pg_catalog.f22x() does not exist", "8"),
            ),
            ("drop function public.f22x()", "DROP FUNCTION"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1403")
def test_pg_catalog_qualifier_reaches_only_pg_catalog(rust_pg: Any) -> None:
    """Every statement naming a routine `pg_catalog.x` looked in `pg_catalog`
    alone: CALL, ALTER, GRANT, COMMENT and DROP each reached `public`'s
    routine of the name (DROP dropped it), and a routine made in
    `pg_catalog` is still found by either name."""
    check(
        rust_pg,
        [
            (
                "create function public.f22y() returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("create procedure public.p22y() language sql as 'select 1'", "CREATE PROCEDURE"),
            (
                "create function public.g22y(int) returns int language sql as 'select $1'",
                "CREATE FUNCTION",
            ),
            (
                "select pg_catalog.g22y(1)",
                ("42883", "function pg_catalog.g22y(integer) does not exist", "8"),
            ),
            (
                "select pg_catalog.nosuch22y()",
                ("42883", "function pg_catalog.nosuch22y() does not exist", "8"),
            ),
            (
                "call pg_catalog.p22y()",
                ("42883", "procedure pg_catalog.p22y() does not exist", "6"),
            ),
            (
                "alter function pg_catalog.f22y() immutable",
                ("42883", "function pg_catalog.f22y() does not exist", None),
            ),
            (
                "grant execute on function pg_catalog.f22y() to public",
                ("42883", "function pg_catalog.f22y() does not exist", None),
            ),
            (
                "comment on function pg_catalog.f22y() is 'x'",
                ("42883", "function pg_catalog.f22y() does not exist", None),
            ),
            (
                "drop function pg_catalog.f22y()",
                ("42883", "function pg_catalog.f22y() does not exist", None),
            ),
            ("drop function if exists pg_catalog.f22y()", "DROP FUNCTION"),
            (
                "drop function pg_catalog.f22y",
                ("42883", 'could not find a function named "pg_catalog.f22y"', None),
            ),
            (
                "drop procedure pg_catalog.p22y()",
                ("42883", "procedure pg_catalog.p22y() does not exist", None),
            ),
            ("select public.f22y()", [(1,)]),
            ("call public.p22y()", "CALL"),
            ("select pg_catalog.upper('a')", [("A",)]),
            (
                "create function pg_catalog.h22y() returns int language sql as 'select 2'",
                "CREATE FUNCTION",
            ),
            (
                "create function public.h22y() returns int language sql as 'select 3'",
                "CREATE FUNCTION",
            ),
            ("select pg_catalog.h22y(), h22y(), public.h22y()", [(2, 2, 3)]),
            ("drop function public.h22y()", "DROP FUNCTION"),
            ("drop function pg_catalog.h22y()", "DROP FUNCTION"),
            ("drop function public.f22y()", "DROP FUNCTION"),
            ("drop procedure public.p22y()", "DROP PROCEDURE"),
            ("drop function public.g22y(int)", "DROP FUNCTION"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1957")
def test_regproc_qualified_name_is_searched_in_its_schema(rust_pg: Any) -> None:
    """`regprocin` looked a qualified name up in its schema alone, built-ins
    included for `pg_catalog`, and its errors print the input as written at
    the literal: `'pg_catalog.h'::regproc` missed a function made there,
    `'public.upper'` found the built-in, a missing schema was 42883, and
    `'public.f'` and `'pg_catalog.f'` printed `"f"` with no position."""
    check(
        rust_pg,
        [
            ("select 'nosuch22z'::regproc", ("42883", 'function "nosuch22z" does not exist', "8")),
            (
                "select 'public.nosuch22z'::regproc",
                ("42883", 'function "public.nosuch22z" does not exist', "8"),
            ),
            (
                "select 'pg_catalog.nosuch22z'::regproc",
                ("42883", 'function "pg_catalog.nosuch22z" does not exist', "8"),
            ),
            (
                "select 'public.upper'::regproc",
                ("42883", 'function "public.upper" does not exist', "8"),
            ),
            (
                "select 'nosuch22s.f'::regproc",
                ("3F000", 'schema "nosuch22s" does not exist', "8"),
            ),
            ("select 'pg_catalog.now'::regproc::text", [("now",)]),
            (
                "select 'Pg_catalog.upper'::regproc",
                ("42725", 'more than one function named "Pg_catalog.upper"', "8"),
            ),
            (
                "create function public.f22z() returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            (
                "select 'pg_catalog.f22z'::regproc",
                ("42883", 'function "pg_catalog.f22z" does not exist', "8"),
            ),
            (
                "create function pg_catalog.h22z() returns int language sql as 'select 2'",
                "CREATE FUNCTION",
            ),
            ("select 'pg_catalog.h22z'::regproc::text, 'h22z'::regproc::text", [("h22z", "h22z")]),
            ("drop function pg_catalog.h22z()", "DROP FUNCTION"),
            ("drop function public.f22z()", "DROP FUNCTION"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1958")
def test_routine_lookup_errors_name_the_schema(rust_pg: Any) -> None:
    """A routine named with no argument list is named as written, schema and
    all (`LookupFuncWithArgs`, `NameListToString`): a user schema's was
    printed bare in its 42883 and 42725."""
    check(
        rust_pg,
        [
            ("create schema s22z", "CREATE SCHEMA"),
            (
                "drop function s22z.nosuch",
                ("42883", 'could not find a function named "s22z.nosuch"', None),
            ),
            (
                "drop function public.nosuch22z",
                ("42883", 'could not find a function named "public.nosuch22z"', None),
            ),
            (
                "create function s22z.k(int) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            (
                "create function s22z.k(text) returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("drop function s22z.k", ("42725", 'function name "s22z.k" is not unique', None)),
            (
                "alter function s22z.k immutable",
                ("42725", 'function name "s22z.k" is not unique', None),
            ),
            ("drop procedure s22z.k", ("42883", 'could not find a procedure named "s22z.k"', None)),
            ("drop schema s22z cascade", "DROP SCHEMA"),
        ],
    )
