"""Tests of divergences found while working RP-1338 (a FULL join's merged
column as a Group Key printed a joined-row key):

- a USING join over another USING join on the same column lost the outer
  merged column's value: both joins named their merged column by its
  position in their own USING list, so the outer one's took the inner one's
  key, and a row only the outer join's right side holds read the inner
  column's NULL.

The expected answers were measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_SETUP = [
    "drop table if exists x1, x2, x3",
    "create table x1 (a int, v text)",
    "create table x2 (a int, w text)",
    "create table x3 (a int, z text)",
    "insert into x1 values (1, 'p'), (2, 'q')",
    "insert into x2 values (2, 'r'), (3, 's')",
    "insert into x3 values (3, 't'), (4, 'u'), (1, 'o')",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.mark.backlog_fixed("RP-1995")
def test_a_full_using_join_over_another_keeps_its_merged_column(dsn: str) -> None:
    """`x1 full join x2 using (a) full join x3 using (a)` returns `a = 4`
    for the row only `x3` holds on PostgreSQL 15.20, and groups it as 4;
    `secantusd-pg` returned NULL for both: the two joins' merged columns
    shared one row key."""
    with psycopg.connect(dsn, autocommit=True) as c:
        for s in _SETUP:
            c.execute(s)
        rows = c.execute(
            "select * from x1 full join x2 using (a) full join x3 using (a) order by 1"
        ).fetchall()
        grouped = c.execute(
            "select a * 2, count(*) from x1 full join x2 using (a) "
            "full join x3 using (a) group by 1 order by 1"
        ).fetchall()
        siblings = c.execute(
            "select * from (x1 full join x2 using (a)) "
            "full join (x3 full join x1 y using (a)) using (a) order by 1"
        ).fetchall()
    assert rows == [
        (1, "p", None, "o"),
        (2, "q", "r", None),
        (3, None, "s", "t"),
        (4, None, None, "u"),
    ]
    assert grouped == [(2, 1), (4, 1), (6, 1), (8, 1)]
    assert siblings == [
        (1, "p", None, "o", "p"),
        (2, "q", "r", None, "q"),
        (3, None, "s", "t", None),
        (4, None, None, "u", None),
    ]
