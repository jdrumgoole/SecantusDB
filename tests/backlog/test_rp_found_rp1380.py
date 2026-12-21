"""Divergences found while working RP-1380 (a shell column's type named as
written).

Fixed with it: a shell column type refused only after the table's other
checks, and ADD COLUMN taking one (RP-1867), and the IF NOT EXISTS
skips of CREATE TABLE and ADD COLUMN raising no notice (RP-1868). Open:
RP-1869, RP-1870, RP-1871 and RP-1872.

An answer is the rows for a query, the command tag for a statement that
returns none, or `(sqlstate, message, position)` for an error. The
expected answers were measured on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DROP = [
    "reset search_path",
    "drop schema if exists s1380 cascade",
]

_SETUP = [
    "create schema s1380",
    "create type s1380.sh",
    "create table s1380.ex (a int)",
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
        return (e.sqlstate, e.diag.message_primary, e.diag.statement_position)


def answers(dsn: str, statements: list[str]) -> tuple[list[Any], list[tuple[str, str]]]:
    """Each statement's answer after `_DROP` and `_SETUP`, and the notices
    the statements raised, as `(sqlstate, message)`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, *_SETUP]:
            c.execute(q)
        notices: list[tuple[str, str]] = []
        c.add_notice_handler(lambda d: notices.append((d.sqlstate or "", d.message_primary or "")))
        return [_answer(c, q) for q in statements], notices


def _shell(q: str, at: str, name: str = "s1380.sh") -> tuple[str, str, str]:
    return ("42704", f'type "{name}" is only a shell', str(q.index(at) + 1))


@pytest.mark.backlog_fixed("RP-1867")
def test_shell_column_refused_in_column_order(dsn: str) -> None:
    """A shell column type was refused only after the table existed (42P07),
    its columns were unique and its CHECK and partition key resolved, and
    ADD COLUMN took one. PostgreSQL looks each column's type up as it
    transforms the column (`transformColumnType`), in the order written,
    and ADD COLUMN after it refuses a name the table holds
    (`ATExecAddColumn`), command by command."""
    create = [
        "create table s1380.ex (x s1380.sh)",
        "create table s1380.d (x s1380.sh, x int)",
        "create table s1380.d (x int, x s1380.sh)",
        "create table s1380.d (x s1380.sh, y nosuch)",
        "create table s1380.d (x s1380.sh, check (zz > 0))",
        "create table s1380.d (x s1380.sh) partition by range (zz)",
        'create table s1380.d (x s1380.sh collate "C")',
        "create table s1380.d (x s1380.sh references nosuch)",
        "create table s1380.d (a serial, x s1380.sh)",
    ]
    alter = [
        "alter table s1380.ex add column y s1380.sh",
        "alter table s1380.ex add column y s1380.sh[]",
        "alter table s1380.ex add column a s1380.sh",
        "alter table s1380.ex add column if not exists a s1380.sh[]",
        "alter table s1380.ex add column ctid s1380.sh",
        "alter table s1380.ex add column if not exists ctid s1380.sh",
        "alter table s1380.ex add column b s1380.sh, add column a int",
        "alter table s1380.ex add column a int, add column b s1380.sh",
        "set search_path = s1380, public",
        "alter table ex add column b sh",
    ]
    got, _ = answers(dsn, create + alter)
    system = ("42701", 'column name "ctid" conflicts with a system column name', None)
    assert got == [
        *[_shell(q, "s1380.sh") for q in create],
        _shell(alter[0], "s1380.sh"),
        ("42704", 'type "s1380.sh[]" does not exist', str(alter[1].index("s1380.sh") + 1)),
        ("42701", 'column "a" of relation "ex" already exists', None),
        "ALTER TABLE",
        system,
        system,
        _shell(alter[6], "s1380.sh"),
        ("42701", 'column "a" of relation "ex" already exists', None),
        "SET",
        _shell(alter[9], "sh", "sh"),
    ]


@pytest.mark.backlog_fixed("RP-1868")
def test_if_not_exists_skip_notices(dsn: str) -> None:
    """CREATE TABLE IF NOT EXISTS over a relation that exists, and ADD
    COLUMN IF NOT EXISTS of a column that does, skipped with no notice.
    PostgreSQL raises 42P07 `relation "ex" already exists, skipping`
    (`transformCreateStmt`) and 42701 `column "a" of relation "ex" already
    exists, skipping` (`check_for_column_name_collision`), the relation
    named bare."""
    got, notices = answers(
        dsn,
        [
            "create table if not exists s1380.ex (a int)",
            "create table if not exists s1380.ex (x s1380.sh)",
            "alter table s1380.ex add column if not exists a int",
        ],
    )
    assert got == ["CREATE TABLE", "CREATE TABLE", "ALTER TABLE"]
    assert notices == [
        ("42P07", 'relation "ex" already exists, skipping'),
        ("42P07", 'relation "ex" already exists, skipping'),
        ("42701", 'column "a" of relation "ex" already exists, skipping'),
    ]


@pytest.mark.backlog_fixed("RP-1869")
def test_shell_type_refused_by_alter_column_type_and_composite(dsn: str) -> None:
    """ALTER COLUMN ... TYPE a shell was 42804 `column "a" cannot be cast
    automatically to type s1380.sh`, and CREATE TYPE ... AS with a
    shell attribute succeeded. PostgreSQL looks both types up
    (`ATPrepAlterColumnType`, `BuildDescForRelation`) and refuses a shell,
    with no position: 42704 `is only a shell`, and its array does not
    exist."""
    got, _ = answers(
        dsn,
        [
            "alter table s1380.ex alter column a type s1380.sh",
            "alter table s1380.ex alter column a type s1380.sh[]",
            "create type s1380.co as (a s1380.sh)",
            "create type s1380.co as (a s1380.sh[])",
        ],
    )
    assert got == [
        ("42704", 'type "s1380.sh" is only a shell', None),
        ("42704", 'type "s1380.sh[]" does not exist', None),
        ("42704", 'type "s1380.sh" is only a shell', None),
        ("42704", 'type "s1380.sh[]" does not exist', None),
    ]


@pytest.mark.backlog_fixed("RP-1870")
def test_three_part_type_name(dsn: str) -> None:
    """A type named `database.schema.type` was 42704 `does not exist`,
    whatever the database. PostgreSQL takes the current database's name
    and refuses another's (`DeconstructQualifiedName`, 0A000)."""
    got, _ = answers(
        dsn,
        [
            "select 1::postgres.pg_catalog.int4",
            "create table s1380.t (x postgres.pg_catalog.int4)",
            "create table s1380.u (x other.pg_catalog.int4)",
            "create table s1380.u (x postgres.s1380.sh)",
        ],
    )
    q = "create table s1380.u (x postgres.s1380.sh)"
    assert [a[:2] if isinstance(a, tuple) else a for a in got] == [
        [(1,)],
        "CREATE TABLE",
        ("0A000", "cross-database references are not implemented: other.pg_catalog.int4"),
        ("42704", 'type "postgres.s1380.sh" is only a shell'),
    ]
    assert got[3][2] == str(q.index("postgres.") + 1)


@pytest.mark.backlog_fixed("RP-1871")
def test_like_expanded_in_place(dsn: str) -> None:
    """CREATE TABLE's `LIKE` was resolved ahead of the columns written
    before it: `(x s1380.sh, like nosuch)` was 42P01 for `nosuch`.
    PostgreSQL transforms the table elements in order
    (`transformCreateStmt`), so the shell column is refused first."""
    q = "create table s1380.l (x s1380.sh, like nosuch)"
    got, _ = answers(dsn, [q, "create table s1380.l (like nosuch, x s1380.sh)"])
    assert got == [
        _shell(q, "s1380.sh"),
        ("42P01", 'relation "nosuch" does not exist', "28"),
    ]


@pytest.mark.backlog_fixed("RP-1872")
def test_later_command_keeps_an_earlier_skip_notice(dsn: str) -> None:
    """ALTER TABLE's commands run in turn: an ADD COLUMN IF NOT EXISTS
    that skips raises its notice before a later command fails. The later
    command's error was raised while planning, before any command ran, so
    the notice was lost."""
    q = "alter table s1380.ex add column if not exists a s1380.sh, add column b s1380.sh"
    got, notices = answers(dsn, [q])
    shell_at = str(q.rindex("s1380.sh") + 1)
    assert got == [("42704", 'type "s1380.sh" is only a shell', shell_at)]
    assert notices == [("42701", 'column "a" of relation "ex" already exists, skipping')]
