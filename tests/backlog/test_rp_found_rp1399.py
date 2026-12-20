"""COMMENT ON TYPE of a user type (RP-1399) and what was found while working
it: RP-1938, fixed with it, and the gap tests of the items filed then.

Each scenario's statements run in one autocommit connection and clean up
after themselves. An answer is the rows for a query, the command tag for a
statement that returns none, or `(sqlstate, message, position)` for an
error. The expected answers were measured on a private PostgreSQL 15.20
cluster.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_found_rp1222 import check


@pytest.mark.backlog_fixed("RP-1399")
def test_comment_on_each_kind_of_type(rust_pg: Any) -> None:
    """A comment on an enum, a composite, a range and its multirange, a
    shell, a domain, a table's row type and an array type is read back
    under the type's oid (each was NULL, and `e[]` commented `e`)."""
    check(
        rust_pg,
        [
            ("create schema s99x", "CREATE SCHEMA"),
            ("create type s99x.e as enum ('a')", "CREATE TYPE"),
            ("create type s99x.c as (a int)", "CREATE TYPE"),
            ("create type s99x.r as range (subtype = int4)", "CREATE TYPE"),
            ("create type s99x.sh", "CREATE TYPE"),
            ("create domain s99x.d as int", "CREATE DOMAIN"),
            ("create table s99x.t (a int)", "CREATE TABLE"),
            ("comment on type s99x.e is 'e'", "COMMENT"),
            ("comment on type s99x.c is 'c'", "COMMENT"),
            ("comment on type s99x.r is 'r'", "COMMENT"),
            ("comment on type s99x.r_multirange is 'mr'", "COMMENT"),
            ("comment on type s99x.sh is 'sh'", "COMMENT"),
            ("comment on type s99x.d is 'd'", "COMMENT"),
            ("comment on type s99x.t is 't'", "COMMENT"),
            ("comment on type s99x.e[] is 'arr'", "COMMENT"),
            ("comment on type s99x.c[] is 'carr'", "COMMENT"),
            (
                "select t.typname::text, d.description from pg_description d"
                " join pg_type t on t.oid = d.objoid"
                " where t.typnamespace = 's99x'::regnamespace order by 1",
                [
                    ("_c", "carr"),
                    ("_e", "arr"),
                    ("c", "c"),
                    ("d", "d"),
                    ("e", "e"),
                    ("r", "r"),
                    ("r_multirange", "mr"),
                    ("sh", "sh"),
                    ("t", "t"),
                ],
            ),
            # The row type's comment is not the table's.
            ("select obj_description('s99x.t'::regclass, 'pg_class')", [(None,)]),
            ("select obj_description('s99x.t'::regtype, 'pg_type')", [("t",)]),
            ("drop schema s99x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1399")
def test_type_comment_follows_its_type(rust_pg: Any) -> None:
    """A type's comment is kept by a rename, a move, a change of its labels
    and a transaction that commits, is dropped by IS NULL and with the
    type, and a new type of the name has none."""
    check(
        rust_pg,
        [
            ("create schema s99x", "CREATE SCHEMA"),
            ("create schema s99y", "CREATE SCHEMA"),
            ("create type s99x.e as enum ('a')", "CREATE TYPE"),
            ("comment on type s99x.e is 'e'", "COMMENT"),
            ("alter type s99x.e add value 'b'", "ALTER TYPE"),
            ("alter type s99x.e rename value 'a' to 'z'", "ALTER TYPE"),
            ("alter type s99x.e rename to e2", "ALTER TYPE"),
            ("alter type s99x.e2 set schema s99y", "ALTER TYPE"),
            ("select obj_description('s99y.e2'::regtype, 'pg_type')", [("e",)]),
            ("begin", "BEGIN"),
            ("comment on type s99y.e2 is 'rolled back'", "COMMENT"),
            ("rollback", "ROLLBACK"),
            ("select obj_description('s99y.e2'::regtype, 'pg_type')", [("e",)]),
            ("comment on type s99y.e2 is null", "COMMENT"),
            ("comment on type s99y.e2 is null", "COMMENT"),
            ("select obj_description('s99y.e2'::regtype, 'pg_type')", [(None,)]),
            ("create type s99x.c as (a int)", "CREATE TYPE"),
            ("comment on type s99x.c is 'c'", "COMMENT"),
            ("set search_path = s99x", "SET"),
            ("comment on type c is 'bare'", "COMMENT"),
            ("reset search_path", "RESET"),
            ("select obj_description('s99x.c'::regtype, 'pg_type')", [("bare",)]),
            ("drop type s99x.c", "DROP TYPE"),
            ("create type s99x.c as (a int)", "CREATE TYPE"),
            ("select obj_description('s99x.c'::regtype, 'pg_type')", [(None,)]),
            ("create table s99x.t (a int)", "CREATE TABLE"),
            ("comment on type s99x.t is 'row'", "COMMENT"),
            ("alter table s99x.t add column b int", "ALTER TABLE"),
            ("select obj_description('s99x.t'::regtype, 'pg_type')", [("row",)]),
            ("drop schema s99x cascade", "DROP SCHEMA"),
            ("drop schema s99y cascade", "DROP SCHEMA"),
            ("select count(*) from pg_description where description = 'row'", [(0,)]),
        ],
    )


@pytest.mark.backlog_fixed("RP-1399")
def test_comment_on_a_missing_type(rust_pg: Any) -> None:
    """COMMENT ON a type that does not exist names it as written, with no
    position (each was COMMENT); a missing schema is 3F000."""
    check(
        rust_pg,
        [
            ("create schema s99x", "CREATE SCHEMA"),
            ("comment on type nosuch99 is 'x'", ("42704", 'type "nosuch99" does not exist', None)),
            (
                "comment on type s99x.nosuch99 is 'x'",
                ("42704", 'type "s99x.nosuch99" does not exist', None),
            ),
            (
                "comment on type public.nosuch99 is 'x'",
                ("42704", 'type "public.nosuch99" does not exist', None),
            ),
            (
                "comment on type nos99.nosuch99 is 'x'",
                ("3F000", 'schema "nos99" does not exist', None),
            ),
            (
                "comment on type pg_temp.nosuch99 is 'x'",
                ("3F000", 'schema "pg_temp" does not exist', None),
            ),
            ("drop schema s99x", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1938")
def test_qualified_underscore_array_name(rust_pg: Any) -> None:
    """A schema-qualified `_` name no type has is that schema's array type
    of the name (it was 42704)."""
    check(
        rust_pg,
        [
            ("create schema s99x", "CREATE SCHEMA"),
            ("create type s99x.e as enum ('a')", "CREATE TYPE"),
            ("select 's99x._e'::regtype::text", [("s99x.e[]",)]),
            ("select to_regtype('s99x._e')::text", [("s99x.e[]",)]),
            ("comment on type s99x._e is 'arr'", "COMMENT"),
            ("select obj_description('s99x.e[]'::regtype, 'pg_type')", [("arr",)]),
            ("drop schema s99x cascade", "DROP SCHEMA"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1941")
def test_drop_schema_cascade_drops_its_internal_functions(rust_pg: Any) -> None:
    """`DROP SCHEMA ... CASCADE` dropped a `language internal` function of the
    schema, as it does any other (it was left in `pg_proc`, its schema lost)."""
    check(
        rust_pg,
        [
            ("create schema s99x", "CREATE SCHEMA"),
            ("create type s99x.sh", "CREATE TYPE"),
            (
                "create function s99x.g99(s99x.sh) returns cstring"
                " language internal immutable strict as 'int4out'",
                "CREATE FUNCTION",
            ),
            (
                "select pronamespace::regnamespace::text from pg_proc where proname = 'g99'",
                [("s99x",)],
            ),
            ("drop schema s99x cascade", "DROP SCHEMA"),
            ("select count(*) from pg_proc where proname = 'g99'", [(0,)]),
        ],
    )


@pytest.mark.backlog_fixed("RP-1942")
def test_shell_completed_with_qualified_io_functions(rust_pg: Any) -> None:
    """A shell of a schema is completed by `CREATE TYPE` naming its I/O
    functions schema-qualified, and kept its comment."""
    check(
        rust_pg,
        [
            ("create schema s99x", "CREATE SCHEMA"),
            ("create type s99x.sh", "CREATE TYPE"),
            ("comment on type s99x.sh is 'shell'", "COMMENT"),
            (
                "create function s99x.sh_in(cstring) returns s99x.sh"
                " language internal immutable strict as 'int4in'",
                "CREATE FUNCTION",
            ),
            (
                "create function s99x.sh_out(s99x.sh) returns cstring"
                " language internal immutable strict as 'int4out'",
                "CREATE FUNCTION",
            ),
            (
                "create type s99x.sh (input = s99x.sh_in, output = s99x.sh_out, like = int4)",
                "CREATE TYPE",
            ),
            ("select obj_description('s99x.sh'::regtype, 'pg_type')", [("shell",)]),
            ("drop schema s99x cascade", "DROP SCHEMA"),
        ],
    )
