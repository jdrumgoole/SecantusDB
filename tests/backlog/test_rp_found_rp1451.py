"""Gap and regression tests for what was found while working RP-1451 (a
partition dropped with its schema), each asserting PostgreSQL 15.20's
answer."""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _error(c: psycopg.Connection, q: str) -> tuple[str | None, str | None, str | None]:
    """The SQLSTATE, message and detail `q` fails with."""
    with pytest.raises(psycopg.Error) as e:
        c.execute(q)
    d = e.value.diag
    return (e.value.sqlstate, d.message_primary, d.message_detail)


@pytest.mark.backlog_fixed("RP-1966")
def test_drop_schema_does_not_name_an_owned_sequence(dsn: str) -> None:
    """A sequence a column owns goes with its table, DEPENDENCY_AUTO,
    unreported; it was named in the notice."""
    notices: list[tuple[str | None, str | None]] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("create schema q1966")
        c.execute("create table q1966.t (id serial)")
        c.execute("create sequence q1966.s owned by q1966.t.id")
        c.add_notice_handler(lambda d: notices.append((d.message_primary, d.message_detail)))
        c.execute("drop schema q1966 cascade")
    assert notices == [("drop cascades to table q1966.t", None)]


@pytest.mark.backlog_fixed("RP-1967")
def test_inherits_from_a_partition_tree_is_refused(dsn: str) -> None:
    """`MergeAttributes` refuses a partitioned table, and a partition, as
    a parent; both were accepted."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists ip1967 cascade")
        c.execute("create table ip1967 (x int) partition by list (x)")
        c.execute(
            "create table ip1967a partition of ip1967 for values in (1) partition by list (x)"
        )
        c.execute("create table ip1967b partition of ip1967a for values in (1)")
        try:
            assert [
                _error(c, f"create table ic1967 () inherits ({p})")
                for p in ("ip1967", "ip1967a", "ip1967b")
            ] == [
                ("42809", 'cannot inherit from partitioned table "ip1967"', None),
                ("42809", 'cannot inherit from partitioned table "ip1967a"', None),
                ("42809", 'cannot inherit from partition "ip1967b"', None),
            ]
        finally:
            c.execute("drop table if exists ip1967 cascade")


@pytest.mark.backlog_fixed("RP-1968")
def test_drop_table_reports_its_partitions_dependants_once(dsn: str) -> None:
    """DROP TABLE of a partitioned table is one deletion: the refusal names
    the table and every dependant of its tree, and CASCADE is one notice.
    The refusal was the partition's own, and each table noticed its own
    dependants."""
    notices: list[tuple[str | None, str | None]] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists xk1968 cascade")
        c.execute("create table xk1968 (x int) partition by list (x)")
        c.execute("create table xk1968a partition of xk1968 for values in (1)")
        c.execute("create view xv1968 as select * from xk1968")
        c.execute("create view xv1968a as select * from xk1968a")
        try:
            assert _error(c, "drop table xk1968") == (
                "2BP01",
                "cannot drop table xk1968 because other objects depend on it",
                "view xv1968a depends on table xk1968a\nview xv1968 depends on table xk1968",
            )
            c.add_notice_handler(lambda d: notices.append((d.message_primary, d.message_detail)))
            c.execute("drop table xk1968 cascade")
            got = list(notices)
        finally:
            c.execute("drop table if exists xk1968 cascade")
    assert got == [
        (
            "drop cascades to 2 other objects",
            "drop cascades to view xv1968a\ndrop cascades to view xv1968",
        )
    ]


@pytest.mark.backlog_fixed("RP-1968")
def test_drop_table_reports_a_nested_tree_in_partition_order(dsn: str) -> None:
    """Each partition's subtree is reported in turn, a sub-partition's
    dependants before its parent's, and the table's own last (measured on
    PostgreSQL 15.20)."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists zp1968 cascade")
        c.execute("create table zp1968 (x int) partition by list (x)")
        c.execute("create table zp1968a partition of zp1968 for values in (1)")
        c.execute(
            "create table zp1968b partition of zp1968 for values in (2) partition by list (x)"
        )
        c.execute("create table zp1968c partition of zp1968b for values in (2)")
        for v, t in [
            ("zv1968p", "zp1968"),
            ("zv1968a", "zp1968a"),
            ("zv1968b", "zp1968b"),
            ("zv1968c", "zp1968c"),
            ("zv1968d", "zp1968a"),
        ]:
            c.execute(f"create view {v} as select * from {t}")
        try:
            assert _error(c, "drop table zp1968") == (
                "2BP01",
                "cannot drop table zp1968 because other objects depend on it",
                "view zv1968a depends on table zp1968a\n"
                "view zv1968d depends on table zp1968a\n"
                "view zv1968c depends on table zp1968c\n"
                "view zv1968b depends on table zp1968b\n"
                "view zv1968p depends on table zp1968",
            )
        finally:
            c.execute("drop table if exists zp1968 cascade")
