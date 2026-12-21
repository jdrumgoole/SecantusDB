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


@pytest.mark.backlog_fixed("RP-1963")
def test_a_partitions_inherited_column_is_refused_by_name(dsn: str) -> None:
    """A partition's columns are its parent's: dropping or retyping one is
    42P16 `cannot drop inherited column`; it used to be 0A000 `ALTER VIEW
    ... this action is not supported yet`, the planner taking the partition
    for the view over its parent it is read through."""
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


@pytest.mark.backlog_fixed("RP-1963")
def test_alter_table_on_a_partition_is_a_tables(dsn: str) -> None:
    """The rest of ALTER TABLE on a partition, as PostgreSQL 15.20 answers:
    the checks read the partition's rows (stored in its tree's root, where
    they used to read none), RENAME COLUMN is refused as inherited, ADD
    COLUMN is 42809, and the partition itself can be renamed."""
    assert _answers(
        dsn,
        [
            "drop table if exists pq9",
            "create table pq9 (x int, y int, z text) partition by list (x)",
            "create table pq9a partition of pq9 for values in (1)",
            "alter table pq9a alter column y set default 5",
            "insert into pq9a(x) values (1)",
            "alter table pq9a alter column z set not null",
            "alter table pq9a rename column y to yy",
            "alter table pq9a add column w int",
            "alter table pq9a add constraint c2 check (y > 100)",
            "alter table pq9a add constraint c3 check (y > 100) not valid",
            "alter table pq9a rename to pq9b",
            "select * from pq9b",
            "create table rf9 (y int primary key)",
            "alter table pq9b add constraint f9 foreign key (y) references rf9",
            "drop table rf9, pq9",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        "ALTER TABLE",
        "INSERT 0 1",
        ("23502", 'column "z" of relation "pq9a" contains null values'),
        ("42P16", 'cannot rename inherited column "y"'),
        ("42809", "cannot add column to a partition"),
        ("23514", 'check constraint "c2" of relation "pq9a" is violated by some row'),
        "ALTER TABLE",
        "ALTER TABLE",
        [(1, 5, None)],
        "CREATE TABLE",
        (
            "23503",
            'insert or update on table "pq9b" violates foreign key constraint "f9"',
        ),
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


@pytest.mark.backlog_fixed("RP-1965")
def test_partexprs_holds_a_key_expression(dsn: str) -> None:
    """`pg_partitioned_table.partexprs` is the key expressions' trees, which
    `pg_get_expr` prints; it was NULL."""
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


@pytest.mark.backlog_fixed("RP-1965")
def test_partexprs_is_null_for_column_keys_and_lists_expressions(dsn: str) -> None:
    """`partexprs` is NULL when every key is a column, and a list of the
    expression keys (`pg_get_expr` prints a list comma-separated) when
    there are several."""
    assert _answers(
        dsn,
        [
            "drop table if exists c1965",
            "drop table if exists m1965",
            "create table c1965 (x int) partition by list (x)",
            "create table m1965 (x int, y int) partition by range (abs(y), x, (x + y))",
            "select partattrs::text, pg_get_expr(partexprs, partrelid)"
            " from pg_partitioned_table where partrelid = 'c1965'::regclass",
            "select partattrs::text, pg_get_expr(partexprs, partrelid)"
            " from pg_partitioned_table where partrelid = 'm1965'::regclass",
            "drop table c1965",
            "drop table m1965",
        ],
    ) == [
        "DROP TABLE",
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        [("1", None)],
        [("0 1 0", "abs(y), (x + y)")],
        "DROP TABLE",
        "DROP TABLE",
    ]
