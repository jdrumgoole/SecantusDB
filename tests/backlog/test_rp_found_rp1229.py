"""Gap and regression tests for what was found while working RP-1229 (a
partition key's column names quoted), each asserting PostgreSQL 15.20's
answer (a private cluster)."""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _answers(dsn: str, statements: list[str]) -> list[object]:
    """Each statement's rows, status, or error: its SQLSTATE, message,
    detail, schema and table."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in statements:
            try:
                cur = c.execute(q)
            except psycopg.Error as e:
                d = e.diag
                out.append(
                    (
                        e.sqlstate,
                        d.message_primary,
                        d.message_detail,
                        d.schema_name,
                        d.table_name,
                    )
                )
                continue
            out.append(cur.fetchall() if cur.description else cur.statusmessage)
    return out


@pytest.mark.backlog_fixed("RP-1450")
def test_an_unrouted_row_names_its_schema_and_table(dsn: str) -> None:
    """`ExecFindPartition` reports `errtable(rel)`, the level that has no
    partition for the row, and the message names the relation without its
    schema. Neither field was sent."""

    def unrouted(table: str, value: int) -> tuple[str, str, str, str, str]:
        return (
            "23514",
            f'no partition of relation "{table}" found for row',
            f'Partition key of the failing row contains ("X") = ({value}).',
            "s1229",
            table,
        )

    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set client_min_messages = error")
        c.execute("drop schema if exists s1229 cascade")
    try:
        assert _answers(
            dsn,
            [
                "create schema s1229",
                'create table s1229.k ("X" int) partition by list ("X")',
                "insert into s1229.k values (1)",
                "create table s1229.k2 partition of s1229.k for values in (1, 2)"
                ' partition by list ("X")',
                "insert into s1229.k values (2)",
            ],
        ) == [
            "CREATE SCHEMA",
            "CREATE TABLE",
            unrouted("k", 1),
            "CREATE TABLE",
            unrouted("k2", 2),
        ]
    finally:
        with psycopg.connect(dsn, autocommit=True) as c:
            c.execute("set client_min_messages = error")
            c.execute("drop schema if exists s1229 cascade")


@pytest.mark.backlog_fixed("RP-1452")
def test_a_constraint_error_names_the_tables_own_schema(dsn: str) -> None:
    """A NOT NULL or CHECK violation in a table outside `public` has its
    schema in the schema field, and the constraint's bare name. The schema
    was `public`, and the constraint `s1452.n_b_check`."""
    fields = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set client_min_messages = error")
        c.execute("drop schema if exists s1452 cascade")
        try:
            c.execute("create schema s1452")
            c.execute("create table s1452.n (a int not null, b int check (b > 0))")
            for values in ("null, 1", "1, -1"):
                try:
                    c.execute(f"insert into s1452.n values ({values})")
                except psycopg.Error as e:
                    d = e.diag
                    fields.append(
                        (
                            e.sqlstate,
                            d.schema_name,
                            d.table_name,
                            d.column_name,
                            d.constraint_name,
                        )
                    )
        finally:
            c.execute("drop schema if exists s1452 cascade")
    assert fields == [
        ("23502", "s1452", "n", "a", None),
        ("23514", "s1452", "n", None, "n_b_check"),
    ]


@pytest.mark.backlog_fixed("RP-1451")
def test_drop_schema_cascade_drops_a_partition_with_its_parent(dsn: str) -> None:
    """The cascade names the partitioned table alone, its partition going
    with it; it listed both, after a notice that the partition did not
    exist."""
    notices: list[str | None] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("create schema s1451")
        c.execute("create table s1451.k (x int) partition by list (x)")
        c.execute("create table s1451.k2 partition of s1451.k for values in (1)")
        c.add_notice_handler(lambda d: notices.append(d.message_primary))
        c.execute("drop schema s1451 cascade")
    assert notices == ["drop cascades to table s1451.k"]


@pytest.mark.backlog_fixed("RP-1451")
def test_drop_schema_reaches_a_partitions_dependants_through_its_parent(
    dsn: str,
) -> None:
    """A partition (a nested one too) depends on its parent with
    DEPENDENCY_AUTO, so neither the RESTRICT refusal nor the CASCADE notice
    names it; a view in another schema over it is reached through the
    parent. Each partition was listed, and the CASCADE warned that each
    was already gone."""
    notices: list[tuple[str | None, str | None]] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set client_min_messages = notice")
        for q in [
            "create schema y1451",
            "create schema y1451b",
            "create table y1451.k (x int) partition by list (x)",
            "create table y1451.k2 partition of y1451.k for values in (1) partition by list (x)",
            "create table y1451.k3 partition of y1451.k2 for values in (1)",
            "create view y1451b.v as select * from y1451.k3",
            "create view y1451.w as select * from y1451.k2",
            "create table y1451.r (z int)",
        ]:
            c.execute(q)
        try:
            assert _answers(dsn, ["drop schema y1451"]) == [
                (
                    "2BP01",
                    "cannot drop schema y1451 because other objects depend on it",
                    "table y1451.k depends on schema y1451\n"
                    "view y1451b.v depends on table y1451.k3\n"
                    "view y1451.w depends on schema y1451\n"
                    "table y1451.r depends on schema y1451",
                    None,
                    None,
                )
            ]
            c.add_notice_handler(lambda d: notices.append((d.message_primary, d.message_detail)))
            c.execute("drop schema y1451 cascade")
        finally:
            c.execute("drop schema if exists y1451 cascade")
            c.execute("drop schema if exists y1451b cascade")
    assert notices[0] == (
        "drop cascades to 4 other objects",
        "drop cascades to table y1451.k\n"
        "drop cascades to view y1451b.v\n"
        "drop cascades to view y1451.w\n"
        "drop cascades to table y1451.r",
    )


@pytest.mark.backlog_fixed("RP-1451")
def test_drop_schema_cascade_drops_an_inheritance_child_once(dsn: str) -> None:
    """An inheritance child is named, as it depends on its parent normally,
    but its parent's drop takes it: there was a notice that it did not
    exist."""
    notices: list[tuple[str | None, str | None]] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("create schema i1451")
        c.execute("create table i1451.p (x int)")
        c.execute("create table i1451.c () inherits (i1451.p)")
        c.add_notice_handler(lambda d: notices.append((d.message_primary, d.message_detail)))
        c.execute("drop schema i1451 cascade")
    assert notices == [
        (
            "drop cascades to 2 other objects",
            "drop cascades to table i1451.p\ndrop cascades to table i1451.c",
        )
    ]


@pytest.mark.backlog_fixed("RP-1449")
def test_a_key_column_may_start_with_a_parenthesis(dsn: str) -> None:
    """A key column named `(x` is a column, not an expression; the CREATE
    was 42601, the key read as an expression's text."""
    answer = _answers(
        dsn,
        [
            "drop table if exists p1449",
            'create table p1449 ("(x" int) partition by list ("(x")',
            "select pg_get_partkeydef('p1449'::regclass)",
            "drop table if exists p1449",
        ],
    )
    assert answer == ["DROP TABLE", "CREATE TABLE", [('LIST ("(x")',)], "DROP TABLE"]
