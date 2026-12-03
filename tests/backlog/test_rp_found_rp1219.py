"""Gap tests of the divergences found while working RP-1219 (a bare type
name in a DDL statement reached `public` when the path did not): RP-1368
(a `public.`-qualified composite type was a second type `DROP TYPE` could
not reach), RP-1369 (a composite `public` holds was still reached as a
relation with `public` off the path), RP-1370 (`COMMENT ON COLUMN` of a
composite type's attribute was 42P01) and RP-1371 (a notice the planner
raised was sent after the executor's).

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
    "drop schema if exists s1219 cascade",
    "drop table if exists public.pt1219",
    "drop type if exists public.c1219 cascade",
    "drop type if exists public.e1219 cascade",
    "drop domain if exists public.d1219",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for q in _DROP:
            c.execute(q)


def answers(dsn: str, statements: list[str], notices: list[str] | None = None) -> list[Any]:
    """Each statement's answer, after `_DROP` and `create schema s1219`;
    the notices the statements raise are appended to `notices`."""
    out: list[Any] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, "create schema s1219"]:
            c.execute(q)
        if notices is not None:
            c.add_notice_handler(lambda d: notices.append(d.message_primary or ""))
        for q in statements:
            try:
                cur = c.execute(q)
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
            except psycopg.Error as e:
                out.append((e.sqlstate, e.diag.message_primary, e.diag.statement_position))
    return out


@pytest.mark.backlog_fixed("RP-1368")
def test_public_qualified_composite_is_public_type(dsn: str) -> None:
    """`create type public.c as (a int)` made `public`'s `c`, the type a
    bare name finds: `drop type c` dropped it, and an enum's name was
    taken (the composite was keyed `public.c`, so `drop type c` was 42704
    and an enum `c` beside it was made)."""
    got = answers(
        dsn,
        [
            "create type public.c1219 as (a int)",
            "create type c1219 as (b int)",
            "drop type c1219",
            "create type e1219 as enum ('x')",
            "create type public.e1219 as (a int)",
            "drop type e1219",
            "select count(*) from pg_type where typname in ('c1219', 'e1219')",
        ],
    )
    assert got == [
        "CREATE TYPE",
        ("42710", 'type "c1219" already exists', None),
        "DROP TYPE",
        "CREATE TYPE",
        ("42710", 'type "e1219" already exists', None),
        "DROP TYPE",
        [(0,)],
    ]


@pytest.mark.backlog_fixed("RP-1369")
def test_hidden_composite_attribute_ddl(dsn: str) -> None:
    """With `public` off the path, `ALTER TYPE c ... ATTRIBUTE` finds no
    relation `c`, and `public.c` keeps its attribute (RENAME renamed it,
    and the other forms were 42809)."""
    missing = ("42P01", 'relation "c1219" does not exist', None)
    got = answers(
        dsn,
        [
            "create type public.c1219 as (a int)",
            "set search_path = s1219",
            "alter type c1219 rename attribute a to b",
            "alter type c1219 add attribute b int",
            "alter type c1219 drop attribute a",
            "alter type c1219 alter attribute a type text",
            "reset search_path",
            "select attname::text from pg_attribute"
            " where attrelid = 'c1219'::regclass and attnum > 0 order by attnum",
        ],
    )
    assert got == [
        "CREATE TYPE",
        "SET",
        missing,
        missing,
        missing,
        missing,
        "RESET",
        [("a",)],
    ]


@pytest.mark.backlog_fixed("RP-1370")
def test_comment_on_composite_column(dsn: str) -> None:
    """A composite type's attribute takes a comment, as a table's column
    does (it was 42P01 `relation "c" does not exist`)."""
    got = answers(
        dsn,
        [
            "create type public.c1219 as (a int)",
            "comment on column c1219.a is 'the a'",
            "select col_description('c1219'::regclass, 1)",
        ],
    )
    assert got == ["CREATE TYPE", "COMMENT", [("the a",)]]


@pytest.mark.backlog_fixed("RP-1371")
def test_drop_if_exists_notices_in_order(dsn: str) -> None:
    """A DROP ... IF EXISTS of several names sent each skipped name's
    notice in the statement's order (a name the path did not reach, which
    the planner skipped, came last)."""
    notices: list[str] = []
    got = answers(
        dsn,
        [
            "create table public.pt1219 (a int)",
            "create type public.c1219 as (a int)",
            "set search_path = s1219",
            "drop table if exists pt1219, s1219.nosuch",
            "drop type if exists c1219, s1219.nosuch",
        ],
        notices,
    )
    assert got == ["CREATE TABLE", "CREATE TYPE", "SET", "DROP TABLE", "DROP TYPE"]
    assert notices == [
        'table "pt1219" does not exist, skipping',
        'table "nosuch" does not exist, skipping',
        'type "c1219" does not exist, skipping',
        'type "s1219.nosuch" does not exist, skipping',
    ]


@pytest.mark.backlog_fixed("RP-1371")
def test_drop_lookups_in_statement_order(dsn: str) -> None:
    """Each DROP kind looks its names up in the statement's order: a
    `public` name the path does not reach after a missing one, and the
    first missing name is the error without IF EXISTS (the unreachable
    name's notice came last, and its error first)."""
    notices: list[str] = []
    got = answers(
        dsn,
        [
            "create table public.pt1219 (a int)",
            "create type public.c1219 as (a int)",
            "create domain public.d1219 as int",
            "set search_path = s1219",
            "drop table if exists s1219.nosuch, pt1219",
            "drop view if exists nosuch, pt1219",
            "drop sequence if exists pt1219, nosuch",
            "drop materialized view if exists nosuch, pt1219",
            "drop type if exists s1219.nosuch, c1219",
            "drop domain if exists d1219, s1219.nosuch",
            "drop table s1219.nosuch, pt1219",
            "drop table pt1219, s1219.nosuch",
            "drop type s1219.nosuch, c1219",
            "drop type c1219, s1219.nosuch",
            "reset search_path",
            "select count(*) from pg_class where relname = 'pt1219'",
            "select count(*) from pg_type where typname in ('c1219', 'd1219')",
        ],
        notices,
    )
    assert got == [
        "CREATE TABLE",
        "CREATE TYPE",
        "CREATE DOMAIN",
        "SET",
        "DROP TABLE",
        "DROP VIEW",
        "DROP SEQUENCE",
        "DROP MATERIALIZED VIEW",
        "DROP TYPE",
        "DROP DOMAIN",
        ("42P01", 'table "nosuch" does not exist', None),
        ("42P01", 'table "pt1219" does not exist', None),
        ("42704", 'type "s1219.nosuch" does not exist', None),
        ("42704", 'type "c1219" does not exist', None),
        "RESET",
        [(1,)],
        [(2,)],
    ]
    assert notices == [
        'table "nosuch" does not exist, skipping',
        'table "pt1219" does not exist, skipping',
        'view "nosuch" does not exist, skipping',
        'view "pt1219" does not exist, skipping',
        'sequence "pt1219" does not exist, skipping',
        'sequence "nosuch" does not exist, skipping',
        'materialized view "nosuch" does not exist, skipping',
        'materialized view "pt1219" does not exist, skipping',
        'type "s1219.nosuch" does not exist, skipping',
        'type "c1219" does not exist, skipping',
        'type "d1219" does not exist, skipping',
        'type "s1219.nosuch" does not exist, skipping',
    ]


@pytest.mark.backlog_fixed("RP-1830")
def test_drop_missing_schema_in_order(dsn: str) -> None:
    """A relation's or index's written schema that does not exist is
    reported in its turn among the DROP's names: its notice, its DEBUG1
    report, or its 3F000 (the planner skipped it, so its notice came last
    and its error first)."""
    notices: list[str] = []
    got = answers(
        dsn,
        [
            "set search_path = s1219",
            "drop table if exists nosuch, nosuchschema.x",
            "drop table if exists nosuchschema.x, nosuch",
            "drop view if exists nosuchschema.v, nosuch",
            "drop sequence if exists nosuchschema.q, nosuch",
            "drop materialized view if exists nosuchschema.m, nosuch",
            "drop index if exists nosuchschema.i, nosuch",
            "drop table nosuch, nosuchschema.x",
            "drop table nosuchschema.x, nosuch",
            "drop index nosuchschema.i, nosuch",
            "set client_min_messages = debug1",
            "drop table if exists nosuchschema.x, s1219.nosuch",
            "reset client_min_messages",
        ],
        notices,
    )
    missing = ("3F000", 'schema "nosuchschema" does not exist', None)
    assert got == [
        "SET",
        "DROP TABLE",
        "DROP TABLE",
        "DROP VIEW",
        "DROP SEQUENCE",
        "DROP MATERIALIZED VIEW",
        "DROP INDEX",
        ("42P01", 'table "nosuch" does not exist', None),
        missing,
        missing,
        "SET",
        "DROP TABLE",
        "RESET",
    ]
    skipped = 'schema "nosuchschema" does not exist, skipping'
    assert notices == [
        'table "nosuch" does not exist, skipping',
        skipped,
        skipped,
        'table "nosuch" does not exist, skipping',
        skipped,
        'view "nosuch" does not exist, skipping',
        skipped,
        'sequence "nosuch" does not exist, skipping',
        skipped,
        'materialized view "nosuch" does not exist, skipping',
        skipped,
        'index "nosuch" does not exist, skipping',
        'relation "nosuchschema.x" does not exist',
        skipped,
        'relation "s1219.nosuch" does not exist',
        'table "nosuch" does not exist, skipping',
    ]
