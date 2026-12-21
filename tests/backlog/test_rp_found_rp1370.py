"""Tests of the divergences found while working RP-1370 (`COMMENT ON
COLUMN` of a composite type's attribute was 42P01; fixed).

Fixed with it: a comment on a sequence, as a table or as a column, made a
table of its name (RP-1691), a missing column's error had a position
(RP-1692), and it did not name the relation as written, nor take a system
column's comment (RP-1694).

Open: a composite type and its relation share one oid (RP-1693), a view's, materialized view's
or sequence's comment is kept by its name (RP-1695), and catalogs have no system columns
(RP-1697).

An answer is the rows for a query, the command tag for a statement that
returns none, or `(sqlstate, message, position, detail)` for an error. The
expected answers were measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DROP = ["reset search_path", "drop schema if exists s1370 cascade"]

DESCRIPTIONS = (
    "select c.relname::text, d.classoid::regclass::text, d.objsubid, d.description"
    " from pg_description d join pg_class c on c.oid = d.objoid"
    " where c.relnamespace = 's1370'::regnamespace order by 1, 3"
)
RELATIONS = (
    "select relname::text, relkind::text from pg_class"
    " where relnamespace = 's1370'::regnamespace order by 1, 2"
)


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for q in _DROP:
            c.execute(q)


def answers(dsn: str, statements: list[str]) -> list[Any]:
    """Each statement's answer, in a new schema `s1370` the path is set to."""
    out: list[Any] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, "create schema s1370", "set search_path = s1370"]:
            c.execute(q)
        for q in statements:
            try:
                cur = c.execute(q)
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
            except psycopg.Error as e:
                d = e.diag
                out.append((e.sqlstate, d.message_primary, d.statement_position, d.message_detail))
    return out


def described(*rows: tuple[str, int, str]) -> list[tuple[str, str, int, str]]:
    """`DESCRIPTIONS`' rows, each `(relation, objsubid, description)`."""
    return [(rel, "pg_class", sub, text) for rel, sub, text in rows]


@pytest.mark.backlog_fixed("RP-1370")
def test_attribute_comment_follows_its_attribute(dsn: str) -> None:
    """The comment is kept by the attribute's `attnum`: a rename of the
    attribute or the type keeps it, a drop removes it, and an attribute
    added with the dropped one's name has none."""
    got = answers(
        dsn,
        [
            "create type c as (a int, b int, d int)",
            "comment on column c.a is 'A'",
            "comment on column c.b is 'B'",
            "comment on column c.d is 'D'",
            "alter type c rename attribute a to z",
            "alter type c drop attribute b",
            "alter type c add attribute b int",
            DESCRIPTIONS,
            "comment on column c.b is 'B2'",
            "comment on column c.d is null",
            "comment on column c.z is ''",
            "alter type c rename to c2",
            DESCRIPTIONS,
            "drop type c2",
            "create type c2 as (a int, b int, d int, e int)",
            DESCRIPTIONS,
        ],
    )
    assert got == [
        "CREATE TYPE",
        *["COMMENT"] * 3,
        *["ALTER TYPE"] * 3,
        described(("c", 1, "A"), ("c", 3, "D")),
        *["COMMENT"] * 3,
        "ALTER TYPE",
        described(("c2", 4, "B2")),
        "DROP TYPE",
        "CREATE TYPE",
        [],
    ]


@pytest.mark.backlog_fixed("RP-1370")
def test_attribute_comment_rolls_back(dsn: str) -> None:
    """A savepoint's rollback, and the block's, restore the comment."""
    got = answers(
        dsn,
        [
            "create type c as (a int)",
            "begin",
            "comment on column c.a is 'A'",
            "savepoint p",
            "comment on column c.a is 'B'",
            "rollback to p",
            DESCRIPTIONS,
            "rollback",
            DESCRIPTIONS,
        ],
    )
    assert got == [
        "CREATE TYPE",
        "BEGIN",
        "COMMENT",
        "SAVEPOINT",
        "COMMENT",
        "ROLLBACK",
        described(("c", 1, "A")),
        "ROLLBACK",
        [],
    ]


@pytest.mark.backlog_fixed("RP-1691")
@pytest.mark.parametrize(
    "comment, error",
    [
        (
            "column q.last_value",
            (
                "42809",
                'cannot set comment on relation "q"',
                None,
                "This operation is not supported for sequences.",
            ),
        ),
        ("table q", ("42809", '"q" is not a table', None, None)),
        ("view q", ("42809", '"q" is not a view', None, None)),
        ("table v", ("42809", '"v" is not a table', None, None)),
        ("table m", ("42809", '"m" is not a table', None, None)),
        ("view m", ("42809", '"m" is not a view', None, None)),
        ("sequence t", ("42809", '"t" is not a sequence', None, None)),
        ("materialized view t", ("42809", '"t" is not a materialized view', None, None)),
    ],
)
def test_comment_on_a_relation_of_another_kind(dsn: str, comment: str, error: Any) -> None:
    """Each is refused and changes nothing. (The first two were `COMMENT`
    and made a table `q`, which outlived the sequence; `table m` was
    `COMMENT`, and the others 42P01.)"""
    got = answers(
        dsn,
        [
            "create sequence q",
            "create table t (a int)",
            "create view v as select 1 as a",
            "create materialized view m as select 1 as a",
            f"comment on {comment} is 'x'",
            RELATIONS,
            "select nextval('q')",
            "drop sequence q",
            RELATIONS,
        ],
    )
    others = [("m", "m"), ("t", "r"), ("v", "v")]
    assert got[4:] == [
        error,
        sorted([*others, ("q", "S")]),
        [(1,)],
        "DROP SEQUENCE",
        others,
    ]


@pytest.mark.backlog_fixed("RP-1692")
def test_missing_column_comment_has_no_position(dsn: str) -> None:
    """The column is looked up by name, outside any expression. (A table's
    had the column's position.)"""
    got = answers(
        dsn,
        [
            "create type c as (a int)",
            "create table t (a int)",
            "comment on column c.z is 'x'",
            "comment on column t.z is 'x'",
        ],
    )
    assert got[2:] == [
        ("42703", 'column "z" of relation "c" does not exist', None, None),
        ("42703", 'column "z" of relation "t" does not exist', None, None),
    ]


@pytest.mark.backlog_fixed("RP-1693")
def test_composite_relation_has_its_own_oid(dsn: str) -> None:
    """The relation drew an oid, then the type: it had shared one."""
    got = answers(
        dsn,
        [
            "create type c as (a int)",
            "select typrelid = 'c'::regclass, typrelid < oid from pg_type"
            " where typname = 'c' and typnamespace = 's1370'::regnamespace",
        ],
    )
    assert got == ["CREATE TYPE", [(True, True)]]


@pytest.mark.backlog_fixed("RP-1694")
@pytest.mark.parametrize(
    "comment, answer",
    [
        (
            "s1370.t.z",
            ("42703", 'column "z" of relation "s1370.t" does not exist', None, None),
        ),
        (
            "s1370.c.z",
            ("42703", 'column "z" of relation "s1370.c" does not exist', None, None),
        ),
        ("t.ctid", "COMMENT"),
    ],
)
def test_comment_on_column_name_as_written(dsn: str, comment: str, answer: Any) -> None:
    """A missing column's error named the relation as written, and a
    table's system column took a comment. (The error named the bare
    relation, and a system column was 42703.)"""
    got = answers(
        dsn,
        [
            "create table t (a int)",
            "create type c as (a int)",
            f"comment on column {comment} is 'x'",
        ],
    )
    assert got[2] == answer


@pytest.mark.backlog_fixed("RP-1694")
def test_system_column_comment_is_read_back(dsn: str) -> None:
    """A system column's comment is kept under its negative attnum, and
    removed by a NULL comment."""
    got = answers(
        dsn,
        [
            "create table t (a int)",
            "comment on column t.ctid is 'x'",
            "comment on column s1370.t.xmin is 'y'",
            "select col_description('t'::regclass, -1), col_description('t'::regclass, -2)",
            "comment on column t.xmin is null",
            "select count(*) from pg_description where objoid = 't'::regclass",
        ],
    )
    assert got == ["CREATE TABLE", "COMMENT", "COMMENT", [("x", "y")], "COMMENT", [(1,)]]


@pytest.mark.backlog_fixed("RP-1695")
def test_sequence_comment_is_read_back(dsn: str) -> None:
    """A sequence's comment was in `pg_description`, as a view's is."""
    got = answers(
        dsn,
        [
            "create sequence q",
            "comment on sequence q is 'x'",
            "select obj_description('q'::regclass)",
        ],
    )
    assert got == ["CREATE SEQUENCE", "COMMENT", [("x",)]]


@pytest.mark.backlog_fixed("RP-1695")
@pytest.mark.parametrize(
    "statements, relation, comment",
    [
        (
            [
                "create view v as select 1 as a",
                "comment on view v is 'old'",
                "drop view v",
                "create view v as select 2 as a",
            ],
            "v",
            None,
        ),
        (
            [
                "create materialized view v as select 1 as a",
                "comment on materialized view v is 'old'",
                "drop materialized view v",
                "create table v (a int)",
            ],
            "v",
            None,
        ),
        (
            [
                "create view w as select 1 as a",
                "comment on view w is 'old'",
                "alter view w rename to renamed",
            ],
            # A name no other case comments on, so a comment outliving its
            # relation could not pass for this one's.
            "renamed",
            "old",
        ),
    ],
    ids=["view dropped", "matview dropped", "view renamed"],
)
def test_comment_follows_its_relation(
    dsn: str, statements: list[str], relation: str, comment: str | None
) -> None:
    """The comment went when the relation was dropped, and stayed when it
    was renamed."""
    got = answers(dsn, [*statements, f"select obj_description('{relation}'::regclass)"])
    assert got[-1] == [(comment,)]


@pytest.mark.backlog_fixed("RP-1696")
def test_temp_composite_regclass(dsn: str) -> None:
    """`pg_temp` found a temporary composite type's relation."""
    got = answers(
        dsn,
        [
            "create type pg_temp.c1370 as (a int)",
            "select 'pg_temp.c1370'::regclass = 'c1370'::regclass",
            "select to_regclass('pg_temp.c1370') = 'c1370'::regclass",
        ],
    )
    assert got == ["CREATE TYPE", [(True,)], [(True,)]]


@pytest.mark.backlog_fixed("RP-1696")
def test_temp_sequence_regclass(dsn: str) -> None:
    """`pg_temp` finds a temporary sequence, a relation of the temp schema."""
    got = answers(
        dsn,
        [
            "create temp sequence s1696",
            "select 'pg_temp.s1696'::regclass = 's1696'::regclass",
            "select to_regclass('pg_temp.s1696') is not null",
        ],
    )
    assert got == ["CREATE SEQUENCE", [(True,)], [(True,)]]


@pytest.mark.backlog("RP-1697")
@pytest.mark.parametrize("column", ["xmin", "ctid"])
@pytest.mark.parametrize("catalog", ["pg_type", "pg_class", "pg_description"])
def test_catalog_system_columns(dsn: str, catalog: str, column: str) -> None:
    """A system catalog is a table with its system columns."""
    assert answers(dsn, [f"select count({column}) > 0 from {catalog}"]) == [[(True,)]]
