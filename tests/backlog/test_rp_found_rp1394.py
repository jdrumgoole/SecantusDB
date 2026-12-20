"""What was found while working RP-1394 (`information_schema` as the creation
namespace): RP-1873, fixed with it, and the gap tests of RP-1874 and RP-1875.

Each scenario's statements run in one autocommit connection and clean up
after themselves. An answer is the rows for a query, the command tag for a
statement that returns none, or `(sqlstate, message, position)` for an
error. The expected answers were measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_found_rp1222 import check


@pytest.mark.backlog_fixed("RP-1873")
def test_written_information_schema_table_is_made_there(rust_pg: Any) -> None:
    """A table made as `information_schema.t` was made there, not in `public` (where
    `pg_class` placed it and its qualified name then found nothing); a `public` table
    of the same name stays apart from it, and one of the schema's views' names is
    taken."""
    check(
        rust_pg,
        [
            ("create table t94x (a int)", "CREATE TABLE"),
            ("insert into t94x values (5)", "INSERT 0 1"),
            (
                "create table information_schema.t94x (a serial primary key, b text)",
                "CREATE TABLE",
            ),
            (
                "select relnamespace::regnamespace::text from pg_class"
                " where relname = 't94x' order by 1",
                [("information_schema",), ("public",)],
            ),
            ("insert into information_schema.t94x (b) values ('x')", "INSERT 0 1"),
            ("update information_schema.t94x set b = 'y'", "UPDATE 1"),
            ("select * from information_schema.t94x", [(1, "y")]),
            ("select * from t94x", [(5,)]),
            ("select 'information_schema.t94x'::regclass::text", [("information_schema.t94x",)]),
            ("select nextval('information_schema.t94x_a_seq')", [(2,)]),
            ("create index i94x on information_schema.t94x (b)", "CREATE INDEX"),
            (
                "select schemaname, indexname from pg_indexes where tablename = 't94x' order by 2",
                [("information_schema", "i94x"), ("information_schema", "t94x_pkey")],
            ),
            ("alter table information_schema.t94x rename to u94x", "ALTER TABLE"),
            ("select * from information_schema.u94x", [(1, "y")]),
            ("drop index information_schema.i94x", "DROP INDEX"),
            ("drop table information_schema.u94x", "DROP TABLE"),
            ("select * from t94x", [(5,)]),
            ("drop table t94x", "DROP TABLE"),
            (
                "create table information_schema.columns (a int)",
                ("42P07", 'relation "columns" already exists', None),
            ),
        ],
    )


@pytest.mark.backlog_fixed("RP-1874")
def test_information_schema_function_by_qualified_name(rust_pg: Any) -> None:
    """A function made in `information_schema` was called and dropped by its
    qualified name."""
    check(
        rust_pg,
        [
            (
                "create function information_schema.f94x() returns int language sql as 'select 1'",
                "CREATE FUNCTION",
            ),
            ("select information_schema.f94x()", [(1,)]),
            ("drop function information_schema.f94x()", "DROP FUNCTION"),
            ("set search_path = information_schema", "SET"),
            ("drop function if exists f94x()", "DROP FUNCTION"),
            ("reset search_path", "RESET"),
        ],
    )


@pytest.mark.backlog_fixed("RP-1875")
def test_information_schema_view_by_bare_name(rust_pg: Any) -> None:
    """A view of `information_schema` on the path was not read by its bare
    name; the path's order decides between it and a user relation."""
    check(
        rust_pg,
        [
            ("set search_path = information_schema", "SET"),
            ("select count(*) > 0 from tables", [(True,)]),
            ("set search_path = public, information_schema", "SET"),
            ("select count(*) > 0 from columns", [(True,)]),
            ("create table public.tables (z int)", "CREATE TABLE"),
            ("select count(*) from tables", [(0,)]),
            ("set search_path = information_schema, public", "SET"),
            ("select count(*) > 0 from tables", [(True,)]),
            ("drop table public.tables", "DROP TABLE"),
            ("reset search_path", "RESET"),
        ],
    )
