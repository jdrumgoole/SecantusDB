"""Found while working RP-1420 (the backend's DEBUG messages): what ALTER
TABLE DROP COLUMN leaves behind. Each expected answer was measured on a
private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        yield c


@pytest.mark.backlog_fixed("RP-1739")
def test_a_column_a_view_reads_is_not_dropped_without_cascade(conn: psycopg.Connection) -> None:
    """On PostgreSQL 15.20 `alter table t drop column a` is 2BP01 while a
    view reads the column, and the view still answers. The column went,
    and the view failed with 42703."""
    conn.execute("create table dc1420 (a int, c int)")
    conn.execute("create view dcv1420 as select a from dc1420")
    try:
        conn.execute("alter table dc1420 drop column a")
        got = None
    except psycopg.Error as e:
        got = (e.sqlstate, e.diag.message_primary, e.diag.message_detail)
    assert got == (
        "2BP01",
        "cannot drop column a of table dc1420 because other objects depend on it",
        "view dcv1420 depends on column a of table dc1420",
    )
    assert conn.execute("select * from dcv1420").fetchall() == []


@pytest.mark.backlog_fixed("RP-1739")
def test_drop_column_cascade_drops_the_view_that_reads_it(conn: psycopg.Connection) -> None:
    """With CASCADE, PostgreSQL 15.20 drops the view (`drop cascades to view
    v`) and the column; a column no view reads is dropped silently."""
    conn.execute("create table dcc1739 (a int, c int)")
    conn.execute("create view dccv1739 as select a from dcc1739")
    notices: list[str] = []
    conn.add_notice_handler(lambda d: notices.append(d.message_primary or ""))
    conn.execute("alter table dcc1739 drop column c")
    assert notices == []
    conn.execute("alter table dcc1739 drop column a cascade")
    assert notices == ["drop cascades to view dccv1739"]
    assert conn.execute("select to_regclass('dccv1739')").fetchone() == (None,)
    assert conn.execute("select count(*) from dcc1739").fetchone() == (0,)


@pytest.mark.backlog("RP-1740")
def test_a_dropped_columns_index_leaves_pg_index(conn: psycopg.Connection) -> None:
    """On PostgreSQL 15.20 a UNIQUE constraint's index goes with the column
    it is over. Here `pg_index` still lists it."""
    conn.execute("create table di1420 (a int, c int unique)")
    conn.execute("alter table di1420 drop column c")
    rows = conn.execute(
        "select indexrelid::regclass::text from pg_index where indrelid = 'di1420'::regclass"
    ).fetchall()
    assert rows == []
