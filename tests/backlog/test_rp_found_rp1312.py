"""Gap tests of divergences found while working RP-1312 (EXPLAIN folding an
`ARRAY[...]` of constants), measured on a fresh private PostgreSQL 15.20
cluster in C.UTF-8 (2026-12-02):

- A WHERE that is one comparison of an `ARRAY[...]` holding a single
  column is refused, `operator does not exist: text[] = integer[]`: the
  array is typed `text[]`. The same comparison ANDed with another, in the
  select list, or with a second member is accepted (RP-1801).
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.mark.backlog_fixed("RP-1801")
def test_a_where_of_an_array_of_one_column(dsn: str) -> None:
    """`where array[x] = array[1]` compared two `integer[]`s; it was 42883."""
    t = f"aw_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:

        def run(sql: str) -> object:
            """The statement's rows (a row count for DML), or its SQLSTATE."""
            try:
                cur = c.execute(sql.format(t=t))
            except psycopg.Error as e:
                return e.sqlstate
            return cur.fetchall() if cur.description else cur.rowcount

        c.execute(f"create table {t} (x int, b int)")
        try:
            c.execute(f"insert into {t} values (1, 2)")
            got = [
                run("select x from {t} where array[x] = array[1]"),
                run("select x from {t} where array[1, 2] @> array[x]"),
                run("select x from {t} where array[b] <@ array[1, 2]"),
                run("update {t} set b = 3 where array[x] = array[1]"),
                run("delete from {t} where array[x] = array[9]"),
            ]
        finally:
            c.execute(f"drop table {t}")
    # 15.20.
    assert got == [[(1,)], [(1,)], [(1,)], 1, 0]


@pytest.mark.backlog_fixed("RP-1801")
def test_a_where_of_an_array_of_one_column_keeps_the_type_mismatch(dsn: str) -> None:
    """Typed by the table, `array[x] = array[1.5]` over an `int` column is
    still `integer[] = numeric[]`, which has no operator (15.20, 42883)."""
    t = f"aw_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (x int)")
        try:
            with pytest.raises(psycopg.Error) as e:
                c.execute(f"select x from {t} where array[x] = array[1.5]")
            assert e.value.sqlstate == "42883"
        finally:
            c.execute(f"drop table {t}")
