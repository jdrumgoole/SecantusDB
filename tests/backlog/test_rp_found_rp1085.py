"""Gap tests of the divergences found while working RP-1085 (a user type
created unqualified under a non-public `search_path` was created in
`public`): RP-1218 (a non-public domain's RENAME is a silent no-op),
RP-1219 (a bare type name in a DDL statement reached `public` when the
path did not), RP-1220 (a type name was not unique across kinds in a
non-public schema) and RP-1222 (a `pg_catalog` written first on the path was
not the creation namespace).

An answer is the rows for a query, the command tag for a statement that
returns none, or `(sqlstate, message, position)` for an error. The
expected answers were measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DROP = [
    "reset search_path",
    "drop schema if exists s85x cascade",
    "drop type if exists pub85x cascade",
    "drop domain if exists pubd85x cascade",
    "drop type if exists pubc85x cascade",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for q in _DROP:
            c.execute(q)


def answers(dsn: str, statements: list[str]) -> list[Any]:
    """Each statement's answer, after `_DROP` and `create schema s85x`."""
    out: list[Any] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, "create schema s85x"]:
            c.execute(q)
        for q in statements:
            try:
                cur = c.execute(q)
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
            except psycopg.Error as e:
                out.append((e.sqlstate, e.diag.message_primary, e.diag.statement_position))
    return out


@pytest.mark.backlog_fixed("RP-1218")
def test_rename_non_public_domain(dsn: str) -> None:
    """`ALTER DOMAIN s.d RENAME TO e` renamed the domain in its schema
    (it answered ALTER DOMAIN and left the name as it was)."""
    got = answers(
        dsn,
        [
            "create domain s85x.dd as int",
            "alter domain s85x.dd rename to ddb",
            "select typname::text from pg_type"
            " where typnamespace = 's85x'::regnamespace and typtype = 'd'",
        ],
    )
    assert got == ["CREATE DOMAIN", "ALTER DOMAIN", [("ddb",)]]


@pytest.mark.backlog_fixed("RP-1218")
def test_renamed_non_public_domain_follows_its_column(dsn: str) -> None:
    """A renamed non-public domain kept its check and its column, answered
    to its new name only, and dropped by it, not by the old one."""
    got = answers(
        dsn,
        [
            "create domain s85x.dd as int check (value > 0)",
            "create table s85x.t (a s85x.dd)",
            "alter domain s85x.dd rename to ddb",
            "insert into s85x.t values (1)",
            "insert into s85x.t values (-1)",
            "select format_type(atttypid, atttypmod) from pg_attribute"
            " where attrelid = 's85x.t'::regclass and attname = 'a'",
            "select 3::s85x.ddb",
            "select 3::s85x.dd",
            "alter domain s85x.ddb rename to ddb",
            "drop domain s85x.dd",
            "drop domain s85x.ddb cascade",
        ],
    )
    assert got == [
        "CREATE DOMAIN",
        "CREATE TABLE",
        "ALTER DOMAIN",
        "INSERT 0 1",
        ("23514", 'value for domain s85x.ddb violates check constraint "dd_check"', None),
        [("s85x.ddb",)],
        [(3,)],
        ("42704", 'type "s85x.dd" does not exist', "11"),
        ("42710", 'type "ddb" already exists', None),
        ("42704", 'type "s85x.dd" does not exist', None),
        "DROP DOMAIN",
    ]


@pytest.mark.backlog_fixed("RP-1219")
def test_bare_drop_type_misses_public_off_path(dsn: str) -> None:
    """With `public` off the path, a bare `DROP TYPE` did not reach it (it
    dropped `public.pub85x` under IF EXISTS)."""
    got = answers(
        dsn,
        [
            "create type public.pub85x as enum ('a')",
            "set search_path = s85x",
            "drop type if exists pub85x",
            "drop type pub85x",
            "reset search_path",
            "select count(*) from pg_type where typname = 'pub85x'",
        ],
    )
    assert got == [
        "CREATE TYPE",
        "SET",
        "DROP TYPE",
        ("42704", 'type "pub85x" does not exist', None),
        "RESET",
        [(1,)],
    ]


@pytest.mark.backlog_fixed("RP-1219")
def test_bare_type_ddl_misses_public_off_path(dsn: str) -> None:
    """With `public` off the path, every DDL statement naming a bare type
    `public` holds found nothing: 42704 with no position, or IF EXISTS's
    notice, and the types were left as they were (each statement was
    answered by `public`'s type, a domain or an enum)."""
    got = answers(
        dsn,
        [
            "create type public.pub85x as enum ('a')",
            "create domain public.pubd85x as int",
            "create type public.pubc85x as (a int)",
            "set search_path = s85x",
            "drop domain pub85x",
            "drop domain if exists pubd85x",
            "drop type pubd85x",
            "drop type pubc85x",
            "drop type if exists pub85x, pubc85x",
            "comment on type pub85x is 'x'",
            "comment on domain pubd85x is 'x'",
            "alter type pub85x rename to q85x",
            "alter type pub85x add value 'b'",
            "alter type pub85x owner to postgres",
            "alter type pub85x set schema s85x",
            "alter domain pubd85x set default 1",
            "alter domain pubd85x rename to e85x",
            "reset search_path",
            "select typname::text, typnamespace::regnamespace::text,"
            " obj_description(oid, 'pg_type') from pg_type"
            " where typname in ('pub85x', 'pubd85x', 'pubc85x', 'q85x', 'e85x')"
            " order by 1",
            "select count(*) from pg_enum where enumtypid = 'pub85x'::regtype",
            "drop domain pubd85x",
            "drop type pubc85x",
        ],
    )

    def missing(name: str) -> tuple[str, str, None]:
        return ("42704", f'type "{name}" does not exist', None)

    assert got == [
        "CREATE TYPE",
        "CREATE DOMAIN",
        "CREATE TYPE",
        "SET",
        missing("pub85x"),
        "DROP DOMAIN",
        missing("pubd85x"),
        missing("pubc85x"),
        "DROP TYPE",
        missing("pub85x"),
        missing("pubd85x"),
        missing("pub85x"),
        missing("pub85x"),
        missing("pub85x"),
        missing("pub85x"),
        missing("pubd85x"),
        missing("pubd85x"),
        "RESET",
        [
            ("pub85x", "public", None),
            ("pubc85x", "public", None),
            ("pubd85x", "public", None),
        ],
        [(1,)],
        "DROP DOMAIN",
        "DROP TYPE",
    ]


@pytest.mark.backlog_fixed("RP-1220")
def test_type_name_unique_across_kinds_in_schema(dsn: str) -> None:
    """A schema's types shared one namespace: an enum, a composite or a
    domain could not take a name another kind held there (each was made)."""
    got = answers(
        dsn,
        [
            "create domain s85x.dup as int",
            "create type s85x.dup as enum ('x')",
            "create type s85x.dup as (a int)",
            "create type s85x.dup2 as enum ('x')",
            "create domain s85x.dup2 as int",
        ],
    )
    exists = "42710"
    assert got == [
        "CREATE DOMAIN",
        (exists, 'type "dup" already exists', None),
        (exists, 'type "dup" already exists', None),
        "CREATE TYPE",
        (exists, 'type "dup2" already exists', None),
    ]


@pytest.mark.backlog_fixed("RP-1222")
def test_explicit_pg_catalog_is_creation_namespace(dsn: str) -> None:
    """A `pg_catalog` written first on the path was not where an unqualified
    CREATE landed (3F000, or the next schema): a type is made there, a table
    is refused (42501)."""
    got = answers(
        dsn,
        [
            "set search_path = pg_catalog",
            "create type zz85x as enum ('a')",
            "create table zt85x (a int)",
            "set search_path = pg_catalog, public",
            "create domain zd85x as int",
            "select string_agg(typname || ':' || typnamespace::regnamespace, ',' order by typname)"
            " from pg_type where typname in ('zz85x', 'zd85x')",
            "reset search_path",
            "drop type if exists pg_catalog.zz85x",
            "drop domain if exists pg_catalog.zd85x",
            "drop type if exists public.zz85x",
            "drop domain if exists public.zd85x",
        ],
    )
    assert got[:6] == [
        "SET",
        "CREATE TYPE",
        ("42501", 'permission denied to create "pg_catalog.zt85x"', None),
        "SET",
        "CREATE DOMAIN",
        [("zd85x:pg_catalog,zz85x:pg_catalog",)],
    ]
