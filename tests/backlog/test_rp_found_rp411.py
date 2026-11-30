"""What working RP-411 (an IN subquery across integer types) found:

- EXPLAIN planned a subquery over a relation that does not exist, where
  parse analysis raises 42P01 first (RP-1306, open).

Measured on PostgreSQL 15.20 (a private cluster).
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> str:
    return _dsn(rust_pg) + " dbname=postgres"


def _sqlstate(c: psycopg.Connection, sql: str) -> tuple[str | None, str]:
    try:
        c.execute(sql)
    except psycopg.Error as e:
        return e.sqlstate, str(e).splitlines()[0]
    return None, "no error"


@pytest.mark.backlog("RP-1306")
def test_explain_of_a_subquery_over_a_missing_relation(dsn: str) -> None:
    """EXPLAIN of a sublink naming a missing relation printed a Seq Scan."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists e1306")
        c.execute("create table e1306 (a int, b text)")
        answers = {
            q: _sqlstate(c, f"explain select * from e1306 where {q}")
            for q in [
                "a in (select a from nosuch1306)",
                "exists (select 1 from nosuch1306)",
                "a = (select a from nosuch1306)",
            ]
        }
    missing = ("42P01", 'relation "nosuch1306" does not exist')
    assert answers == {
        "a in (select a from nosuch1306)": missing,
        "exists (select 1 from nosuch1306)": missing,
        "a = (select a from nosuch1306)": missing,
    }
