"""Tests of the divergences found while working RP-1365 (a `DROP TYPE` /
`DROP DOMAIN` of a missing type carried a position and lost a `public.`
qualifier): RP-1698..RP-1701 and RP-1708,
fixed with it, and RP-1702.

An answer is `(sqlstate, message, position, hint)`, a command tag or rows.
The expected answers were measured on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

CLEANUP = [
    "reset search_path",
    "drop schema if exists s1365 cascade",
    "drop table if exists t1365, u1365",
    "drop type if exists e1365, f1365, x1365 cascade",
    "drop domain if exists d1365 cascade",
]


@pytest.fixture
def dsn(rust_pg: object) -> Iterator[str]:
    out = _dsn(rust_pg) + " dbname=postgres"
    yield out
    with psycopg.connect(out, autocommit=True) as c:
        for q in CLEANUP:
            c.execute(q)


def answers(dsn: str, statements: list[str], notices: list[str] | None = None) -> list[Any]:
    out: list[Any] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("create schema s1365")
        if notices is not None:
            c.add_notice_handler(lambda d: notices.append(d.message_primary or ""))
        for q in statements:
            try:
                cur = c.execute(q)
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
            except psycopg.Error as e:
                d = e.diag
                out.append((e.sqlstate, d.message_primary, d.statement_position, d.message_hint))
    return out


def requires(name: str) -> tuple[str, str, None, str]:
    """`t[]` is its element type's to drop."""
    return (
        "2BP01",
        f"cannot drop type {name}[] because type {name} requires it",
        None,
        f"You can drop type {name} instead.",
    )


def pinned(name: str) -> tuple[str, str, None, None]:
    message = f"cannot drop type {name} because it is required by the database system"
    return ("2BP01", message, None, None)


def not_a_domain(name: str) -> tuple[str, str, None, None]:
    return ("42809", f'"{name}" is not a domain', None, None)


def missing(name: str) -> tuple[str, str, None, None]:
    return ("42704", f'type "{name}" does not exist', None, None)


@pytest.mark.backlog_fixed("RP-1698")
def test_drop_of_an_array_type(dsn: str) -> None:
    """`DROP TYPE t[]` dropped `t`, and `DROP DOMAIN d[]` dropped `d`."""
    got = answers(
        dsn,
        [
            "create type e1365 as enum ('a')",
            "create type s1365.c as (a int)",
            "create domain d1365 as int",
            "drop type e1365[]",
            "drop type if exists public.e1365[] cascade",
            "drop type s1365.c[]",
            "drop type d1365[]",
            "drop domain d1365[]",
            "drop domain if exists public.d1365[]",
            "drop type nosuch1365[]",
            "drop type int4[]",
            "drop domain int4[]",
            "select typname::text from pg_type"
            " where typname in ('e1365', 'c', 'd1365') and typtype <> 'b' order by 1",
        ],
    )
    assert got == [
        "CREATE TYPE",
        "CREATE TYPE",
        "CREATE DOMAIN",
        requires("e1365"),
        requires("e1365"),
        requires("s1365.c"),
        requires("d1365"),
        not_a_domain("d1365[]"),
        not_a_domain("public.d1365[]"),
        missing("nosuch1365[]"),
        pinned("integer[]"),
        not_a_domain("int4[]"),
        [("c",), ("d1365",), ("e1365",)],
    ]


@pytest.mark.backlog_fixed("RP-1699")
def test_drop_type_qualified_name(dsn: str) -> None:
    """A missing schema was a missing type; another database's name and
    one of too many parts were too, and IF EXISTS skipped them."""
    notices: list[str] = []
    crossdb = "cross-database references are not implemented: otherdb.public.x"
    dots = "improper qualified name (too many dotted names): a.b.c.d"
    got = answers(
        dsn,
        [
            "drop type nosch1365.t",
            "drop domain nosch1365.d",
            "drop type if exists x1365, nosch1365.t, public.x1365",
            "drop domain if exists nosch1365.d",
            "drop type otherdb.public.x",
            "drop domain if exists otherdb.public.x",
            "drop type a.b.c.d",
            "drop domain if exists a.b.c.d",
            "drop type postgres.public.x1365",
        ],
        notices,
    )
    no_schema = ("3F000", 'schema "nosch1365" does not exist', None, None)
    assert got == [
        no_schema,
        no_schema,
        "DROP TYPE",
        "DROP DOMAIN",
        ("0A000", crossdb, None, None),
        ("0A000", crossdb, None, None),
        ("42601", dots, None, None),
        ("42601", dots, None, None),
        missing("postgres.public.x1365"),
    ]
    assert notices == [
        'type "x1365" does not exist, skipping',
        'schema "nosch1365" does not exist, skipping',
        'type "public.x1365" does not exist, skipping',
        'schema "nosch1365" does not exist, skipping',
    ]


@pytest.mark.backlog_fixed("RP-1700")
def test_drop_domain_of_another_kind(dsn: str) -> None:
    """A built-in, a shell type and a type outside `public` were missing to
    DROP DOMAIN, and `pg_catalog.int4` to DROP TYPE; each is named as
    written, whatever schema the path found it in."""
    got = answers(
        dsn,
        [
            "create type e1365 as enum ('a')",
            "create type x1365",
            "create type s1365.e as enum ('a')",
            "create type pg_temp.tt1365 as enum ('a')",
            "drop domain public.e1365",
            "drop domain x1365",
            "drop domain s1365.e",
            "drop domain pg_temp.tt1365",
            "drop type pg_temp.nosuch1365",
            "set search_path = s1365, public",
            "drop domain if exists e",
            "drop domain int4",
            "drop domain int",
            "drop type int4",
            "drop type int",
            "drop type pg_catalog.text",
            "drop type public.int4",
        ],
    )
    assert got == [
        "CREATE TYPE",
        "CREATE TYPE",
        "CREATE TYPE",
        "CREATE TYPE",
        not_a_domain("public.e1365"),
        not_a_domain("x1365"),
        not_a_domain("s1365.e"),
        not_a_domain("pg_temp.tt1365"),
        missing("pg_temp.nosuch1365"),
        "SET",
        not_a_domain("e"),
        not_a_domain("int4"),
        not_a_domain("pg_catalog.int4"),
        pinned("integer"),
        pinned("integer"),
        pinned("text"),
        missing("public.int4"),
    ]


@pytest.mark.backlog_fixed("RP-1701")
def test_drop_type_looks_every_name_up_first(dsn: str) -> None:
    """A missing name after one that could not be dropped was never
    reached, and a type named twice was missing the second time."""
    got = answers(
        dsn,
        [
            "create domain d1365 as int",
            "create table t1365 (a d1365)",
            "create type e1365 as enum ('a')",
            "drop type t1365, nosuch1365",
            "drop type int4, nosuch1365",
            "drop type d1365, nosuch1365",
            "drop type e1365, public.nosuch1365",
            "drop type e1365, public.e1365",
        ],
    )
    assert got == [
        "CREATE DOMAIN",
        "CREATE TABLE",
        "CREATE TYPE",
        missing("nosuch1365"),
        missing("nosuch1365"),
        missing("nosuch1365"),
        missing("public.nosuch1365"),
        "DROP TYPE",
    ]


@pytest.mark.backlog_fixed("RP-1708")
def test_drop_type_with_its_composite(dsn: str) -> None:
    """A type dropped with the composite type that has a field of it was
    refused: the field was reported as a dependent. A field of another
    composite still is one."""
    got = answers(
        dsn,
        [
            "create type e1365 as enum ('a')",
            "create type f1365 as (x e1365, y e1365[])",
            "create type x1365 as (z e1365)",
            "drop type e1365, f1365",
            "drop type x1365",
            "drop type e1365, f1365",
            "select count(*) from pg_type where typname in ('e1365', 'f1365', 'x1365')",
        ],
    )
    message = "cannot drop desired object(s) because other objects depend on them"
    hint = "Use DROP ... CASCADE to drop the dependent objects too."
    assert got == [
        "CREATE TYPE",
        "CREATE TYPE",
        "CREATE TYPE",
        ("2BP01", message, None, hint),
        "DROP TYPE",
        "DROP TYPE",
        [(0,)],
    ]


@pytest.mark.backlog_fixed("RP-1702")
def test_alter_of_a_missing_public_type(dsn: str) -> None:
    """Each lost the `public.` qualifier, and the COMMENT had a position."""
    got = answers(
        dsn,
        [
            "alter domain public.nosuchd1365 set not null",
            "alter type public.nosucht1365 owner to postgres",
            "comment on domain public.nosuchd1365 is 'x'",
        ],
    )
    assert got == [
        missing("public.nosuchd1365"),
        missing("public.nosucht1365"),
        missing("public.nosuchd1365"),
    ]
