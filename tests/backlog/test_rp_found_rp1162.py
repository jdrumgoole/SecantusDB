"""What working RP-1162 (a GROUP BY ordered by its keys) found:

- A GROUP BY of a column and an expression, ordered by the expression
  alone, returned the rows of one expression value in the HashAggregate's
  order, where PostgreSQL's GroupAggregate over a Sort by both keys returns
  them by the column too (RP-1987, open).

Measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_explain_costs import _ANALYSED, fresh_db


@pytest.mark.backlog("RP-1987")
def test_an_order_by_prefix_of_the_group_keys_orders_the_rest(rust_pg: Any) -> None:
    """`group by e.b, e.a % 3 order by 2` over 1000 analysed rows is a
    GroupAggregate over a Sort by `((a % 3)), b` on PostgreSQL 15.20, so
    the rows of each `a % 3` come back ordered by `b`; here they came back
    in the HashAggregate's order."""
    with psycopg.connect(fresh_db(_dsn(rust_pg))) as c:
        for s in _ANALYSED:
            c.execute(s)
        rows = c.execute(
            "select e.b, e.a % 3, count(*) from e group by e.b, e.a % 3 order by 2"
        ).fetchall()
        c.rollback()
    counts = {
        0: [33, 33, 33, 34, 33, 33, 34, 33, 33, 34],
        1: [34, 34, 33, 33, 34, 33, 33, 34, 33, 33],
        2: [33, 33, 34, 33, 33, 34, 33, 33, 34, 33],
    }
    assert rows == [(f"v{i}", m, counts[m][i]) for m in range(3) for i in range(10)]
