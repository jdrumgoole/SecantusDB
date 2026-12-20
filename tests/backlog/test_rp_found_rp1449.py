"""Gap and regression tests for what was found while working RP-1449 (a
partition key column whose name starts with a parenthesis), each asserting
PostgreSQL 15.20's answer (a private cluster)."""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _answers(dsn: str, statements: list[str]) -> list[object]:
    """Each statement's rows, status, or error: its SQLSTATE and message."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set client_min_messages = error")
        for q in statements:
            try:
                cur = c.execute(q)
            except psycopg.Error as e:
                out.append((e.sqlstate, e.diag.message_primary))
                continue
            out.append(cur.fetchall() if cur.description else cur.statusmessage)
    return out


def _key(verb: str, column: str, table: str) -> tuple[str, str]:
    return (
        "42P16",
        f'cannot {verb} column "{column}" because it is part of the partition'
        f' key of relation "{table}"',
    )


@pytest.mark.backlog_fixed("RP-1962")
def test_a_partition_key_column_can_be_neither_dropped_nor_retyped(dsn: str) -> None:
    """`has_partition_attrs`: a column the key names, or one a key
    expression reads, stays as it is. Both used to be done, the drop
    leaving a key over a column that no longer existed."""
    assert _answers(
        dsn,
        [
            "drop table if exists k1449a, k1449b",
            'create table k1449a (x int, "(y" int) partition by list (x)',
            "alter table k1449a drop column x",
            "alter table k1449a alter column x type bigint",
            'create table k1449b (x int, "(y" int) partition by list ((x + "(y"))',
            'alter table k1449b drop column "(y"',
            "alter table k1449b drop column if exists x",
            'alter table k1449b alter column "(y" type bigint',
            'alter table k1449a drop column "(y"',
            "drop table k1449a, k1449b",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        _key("drop", "x", "k1449a"),
        _key("alter", "x", "k1449a"),
        "CREATE TABLE",
        _key("drop", "(y", "k1449b"),
        _key("drop", "x", "k1449b"),
        _key("alter", "(y", "k1449b"),
        "ALTER TABLE",
        "DROP TABLE",
    ]


@pytest.mark.backlog("RP-1963")
def test_a_partitions_inherited_column_is_refused_by_name(dsn: str) -> None:
    """A partition's columns are its parent's: dropping or retyping one is
    42P16 `cannot drop inherited column`; here it is 0A000 `ALTER VIEW ...
    this action is not supported yet`."""
    assert _answers(
        dsn,
        [
            "drop table if exists p1449",
            "create table p1449 (x int, y int) partition by list (x)",
            "create table p1449a partition of p1449 for values in (1)",
            "alter table p1449a drop column y",
            "alter table p1449a alter column y type bigint",
            "drop table p1449",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        ("42P16", 'cannot drop inherited column "y"'),
        ("42P16", 'cannot alter inherited column "y"'),
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1964")
def test_alter_column_type_to_an_unknown_type_is_42704(dsn: str) -> None:
    """`ATPrepAlterColumnType` looked the type up: 42704; here it was 42804
    `column "x" cannot be cast automatically to type nosuchtype`."""
    assert _answers(
        dsn,
        [
            "drop table if exists t1449",
            "create table t1449 (x int)",
            "alter table t1449 alter column x type nosuchtype",
            "drop table t1449",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        ("42704", 'type "nosuchtype" does not exist'),
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1964")
def test_alter_partition_key_to_an_unknown_type_is_42p16(dsn: str) -> None:
    """`ATPrepAlterColumnType` refuses a partition key column before it looks
    the new type up, so the 42P16 wins over the 42704."""
    assert _answers(
        dsn,
        [
            "drop table if exists k1449",
            "create table k1449 (x int) partition by range (x)",
            "alter table k1449 alter column x type nosuchtype",
            "drop table k1449",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        (
            "42P16",
            'cannot alter column "x" because it is part of the partition key of relation "k1449"',
        ),
        "DROP TABLE",
    ]


@pytest.mark.backlog("RP-1965")
def test_partexprs_holds_a_key_expression(dsn: str) -> None:
    """`pg_partitioned_table.partexprs` is the key expressions' trees, which
    `pg_get_expr` prints; here it is NULL."""
    assert _answers(
        dsn,
        [
            "drop table if exists e1449",
            "create table e1449 (x int, y int) partition by range (x, (x + y))",
            "select partattrs::text, pg_get_expr(partexprs, partrelid)"
            " from pg_partitioned_table where partrelid = 'e1449'::regclass",
            "drop table e1449",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        [("1 0", "(x + y)")],
        "DROP TABLE",
    ]
