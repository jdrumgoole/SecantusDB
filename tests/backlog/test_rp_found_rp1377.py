"""RP-1377: a range's multirange has a name and a schema of its own
(`multirange_type_name`, `DefineRange`), which renaming or moving the range
leaves as they are, and the divergences found while working it.

Fixed with it: a multirange that could be neither renamed, moved nor
refused by name at DROP (RP-1857). Fixed after it: a range's constructors
renamed and moved with it (RP-1858).

An answer is the rows for a query, the command tag for a statement that
returns none, or `(sqlstate, message, detail, hint)` for an error. The
expected answers were measured on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DROP = [
    "drop schema if exists s1377 cascade",
    "drop schema if exists o1377 cascade",
    "drop type if exists public.r2",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for q in _DROP:
            c.execute(q)


def _answer(c: psycopg.Connection[Any], q: str) -> Any:
    try:
        cur = c.execute(q)
        return cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        d = e.diag
        return (e.sqlstate, d.message_primary, d.message_detail, d.message_hint)


def answers(dsn: str, statements: list[str]) -> list[Any]:
    """Each statement's answer, after `_DROP` and the two schemas."""
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, "create schema s1377", "create schema o1377"]:
            c.execute(q)
        return [_answer(c, q) for q in statements]


@pytest.mark.backlog_fixed("RP-1377")
def test_multirange_type_name_names_it_in_its_own_schema(dsn: str) -> None:
    """`multirange_type_name` named the multirange and its schema, which
    the multirange kept when the range was renamed and moved; its
    constructors were made beside the range."""
    got = answers(
        dsn,
        [
            "create type s1377.r as range (subtype = int4, multirange_type_name = o1377.mr)",
            "select typname::text, typnamespace::regnamespace::text,"
            " typarray::regtype::text from pg_type where typname in ('r', 'mr', '_mr')"
            " order by 1",
            "select 'o1377.mr'::regtype::text, '{[1,2)}'::o1377.mr::text,"
            " pg_typeof(multirange(s1377.r(1, 3)))::text,"
            " pg_typeof(range_agg(s1377.r(1, 3)))::text",
            "select s1377.mr(s1377.r(1, 3))::text",
            "select o1377.mr(s1377.r(1, 3))::text",
            "select rngmultitypid::regtype::text from pg_range where rngtypid = 's1377.r'::regtype",
            "alter type s1377.r rename to r2",
            "alter type s1377.r2 set schema public",
            "select typname::text, typnamespace::regnamespace::text from pg_type"
            " where typname in ('r2', 'mr') order by 1",
            "drop type public.r2",
            # Unqualified, the name lands in the creation schema, not the
            # range's.
            "create type s1377.q as range (subtype = int4, multirange_type_name = m1377)",
            "select typnamespace::regnamespace::text from pg_type where typname = 'm1377'",
        ],
    )
    assert got == [
        "CREATE TYPE",
        [("_mr", "o1377", "-"), ("mr", "o1377", "o1377.mr[]"), ("r", "s1377", "s1377.r[]")],
        [("o1377.mr", "{[1,2)}", "o1377.mr", "o1377.mr")],
        [("{[1,3)}",)],
        (
            "42883",
            "function o1377.mr(s1377.r) does not exist",
            None,
            "No function matches the given name and argument types. You might need"
            " to add explicit type casts.",
        ),
        [("o1377.mr",)],
        "ALTER TYPE",
        "ALTER TYPE",
        [("mr", "o1377"), ("r2", "public")],
        "DROP TYPE",
        "CREATE TYPE",
        [("public",)],
    ]


@pytest.mark.backlog_fixed("RP-1377")
def test_multirange_type_name_refusals(dsn: str) -> None:
    """A taken name, a shell, a missing schema, the option twice or as a
    number were each refused as `DefineRange` refuses them."""
    got = answers(
        dsn,
        [
            "create type s1377.r as range (subtype = int4, multirange_type_name = o1377.mr)",
            "create type s1377.q as range (subtype = int4, multirange_type_name = o1377.mr)",
            "create table s1377.t (x int)",
            "create type s1377.q as range (subtype = int4, multirange_type_name = s1377.t)",
            "create type s1377.sh",
            "create type s1377.q as range (subtype = int4, multirange_type_name = s1377.sh)",
            "create type s1377.q as range (subtype = int4, multirange_type_name = nosuch.m)",
            "create type s1377.q as range (subtype = int4,"
            " multirange_type_name = s1377.a, multirange_type_name = s1377.b)",
            "create type s1377.q as range (subtype = int4, multirange_type_name = 5)",
            "create type s1377.q as range"
            " (subtype = int4, multirange_type_name = pg_catalog.int4multirange)",
            # The derived name is not checked when a name is given.
            "create type s1377.q_multirange as enum ('a')",
            "create type s1377.q as range (subtype = int4, multirange_type_name = s1377.zz)",
        ],
    )
    assert got == [
        "CREATE TYPE",
        ("42710", 'type "mr" already exists', None, None),
        "CREATE TABLE",
        ("42710", 'type "t" already exists', None, None),
        "CREATE TYPE",
        ("XX000", "cannot assign new OID to existing shell type", None, None),
        ("3F000", 'schema "nosuch" does not exist', None, None),
        ("42601", "conflicting or redundant options", None, None),
        ("42601", "argument of multirange_type_name must be a name", None, None),
        ("42710", 'type "int4multirange" already exists', None, None),
        "CREATE TYPE",
        "CREATE TYPE",
    ]


@pytest.mark.backlog_fixed("RP-1377")
def test_multirange_named_as_its_range(dsn: str) -> None:
    """A multirange given its own range's name failed on `pg_type`'s
    unique index, which `DefineRange` reaches before it can see the range."""
    got = answers(
        dsn,
        ["create type s1377.q as range (subtype = int4, multirange_type_name = s1377.q)"],
    )
    code, message, detail, hint = got[0]
    assert (code, message, hint) == (
        "23505",
        'duplicate key value violates unique constraint "pg_type_typname_nsp_index"',
        None,
    )
    assert detail.startswith("Key (typname, typnamespace)=(q, ")


@pytest.mark.backlog_fixed("RP-1857")
def test_multirange_renamed_moved_and_kept(dsn: str) -> None:
    """A multirange was renamed and moved by its own name, a column of it
    following, and DROP refused it for its range, under CASCADE too."""
    got = answers(
        dsn,
        [
            "create type s1377.k as range (subtype = int4, multirange_type_name = o1377.km)",
            "create table s1377.t (m o1377.km)",
            "insert into s1377.t values ('{[1,4)}')",
            "alter type o1377.km rename to km2",
            "select m::text, pg_typeof(m)::text from s1377.t",
            "alter type o1377.km2 set schema s1377",
            "select m::text, pg_typeof(m)::text from s1377.t",
            "select typname::text, typnamespace::regnamespace::text from pg_type"
            " where typtype = 'm' and typnamespace = 's1377'::regnamespace order by 1",
            "alter type s1377.km2 rename to k",
            "drop type s1377.km2",
            "drop type s1377.km2 cascade",
            "create type s1377.r as range (subtype = int4)",
            "drop type s1377.r_multirange",
        ],
    )
    assert got == [
        "CREATE TYPE",
        "CREATE TABLE",
        "INSERT 0 1",
        "ALTER TYPE",
        [("{[1,4)}", "o1377.km2")],
        "ALTER TYPE",
        [("{[1,4)}", "s1377.km2")],
        [("km2", "s1377")],
        ("42710", 'type "k" already exists', None, None),
        (
            "2BP01",
            "cannot drop type s1377.km2 because type s1377.k requires it",
            None,
            "You can drop type s1377.k instead.",
        ),
        (
            "2BP01",
            "cannot drop type s1377.km2 because type s1377.k requires it",
            None,
            "You can drop type s1377.k instead.",
        ),
        "CREATE TYPE",
        (
            "2BP01",
            "cannot drop type s1377.r_multirange because type s1377.r requires it",
            None,
            "You can drop type s1377.r instead.",
        ),
    ]


@pytest.mark.backlog_fixed("RP-1858")
def test_range_constructors_keep_their_names(dsn: str) -> None:
    """A range's constructors were functions named when the range was
    made: renaming the range renamed neither them nor its multirange's."""
    got = answers(
        dsn,
        [
            "create type s1377.r as range (subtype = int4)",
            "alter type s1377.r rename to r2",
            "select s1377.r(1, 3)::text",
            "select s1377.r2(1, 3)::text",
            "select proname::text, prorettype::regtype::text from pg_proc"
            " where pronamespace = 's1377'::regnamespace order by 1, 2",
        ],
    )
    assert got[2:] == [
        [("[1,3)",)],
        (
            "42883",
            "function s1377.r2(integer, integer) does not exist",
            None,
            "No function matches the given name and argument types. You might need"
            " to add explicit type casts.",
        ),
        [
            ("r", "s1377.r2"),
            ("r", "s1377.r2"),
            ("r_multirange", "s1377.r_multirange"),
            ("r_multirange", "s1377.r_multirange"),
            ("r_multirange", "s1377.r_multirange"),
        ],
    ]


@pytest.mark.backlog_fixed("RP-1858")
def test_range_constructors_stay_in_their_schema(dsn: str) -> None:
    """Moving the range and renaming its multirange left both types'
    constructors where and as `DefineRange` made them."""
    got = answers(
        dsn,
        [
            "create type s1377.r as range (subtype = int4)",
            "alter type s1377.r set schema o1377",
            "select s1377.r(1, 3)::text",
            "select o1377.r(1, 3)::text",
            "alter type s1377.r_multirange rename to mm",
            "select s1377.r_multirange(s1377.r(1, 3))::text",
            "select s1377.mm()::text",
            "select proname::text, prorettype::regtype::text from pg_proc"
            " where pronamespace = 's1377'::regnamespace order by 1, 2",
        ],
    )
    hint = (
        "No function matches the given name and argument types. You might need"
        " to add explicit type casts."
    )
    assert got == [
        "CREATE TYPE",
        "ALTER TYPE",
        [("[1,3)",)],
        ("42883", "function o1377.r(integer, integer) does not exist", None, hint),
        "ALTER TYPE",
        [("{[1,3)}",)],
        ("42883", "function s1377.mm() does not exist", None, hint),
        [
            ("r", "o1377.r"),
            ("r", "o1377.r"),
            ("r_multirange", "s1377.mm"),
            ("r_multirange", "s1377.mm"),
            ("r_multirange", "s1377.mm"),
        ],
    ]
