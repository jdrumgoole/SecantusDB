"""Regression and gap tests for what RP-1322 (a FROM list's WHERE
equalities join the join order search's clauses) covers and found: the
order the rows come out in, with no ORDER BY. Every answer was measured on
PostgreSQL 15.20, on a private cluster."""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_explain_costs import _COMMA, _dsn, fresh_db


def _rows(dsn: str, query: str) -> list[tuple[Any, ...]]:
    with psycopg.connect(fresh_db(dsn)) as c:
        try:
            for statement in _COMMA:
                c.execute(statement)
            return c.execute(query).fetchall()
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-1322")
@pytest.mark.parametrize(
    ("query", "rows"),
    [
        (
            "select f.a, e.a, k.a from f, e, k where f.a = e.a and k.a = f.a and f.c = 5",
            [(n, n, n) for n in (35, 135, 235, 335, 435)],
        ),
        (
            "select f.a, s.a, e.a from f, s, e where e.a = f.a and e.a = s.a and f.a < 40",
            [(n, n, n) for n in range(3, 40, 3)],
        ),
        (
            "select e.a, f.a, s.a from e, f, s where e.a = s.a and f.c = s.c and s.a < 10",
            [
                (s, f + at, s)
                for at in (0, 200, 400, 100, 300)
                for s, f in ((3, 7), (6, 14), (9, 21))
            ],
        ),
    ],
)
def test_a_comma_joins_rows_come_out_in_the_searched_order(
    query: str, rows: list[tuple[int, ...]], rust_pg: Any
) -> None:
    """A three-way comma join over analysed tables ran in the order the FROM
    list made, so its rows came out in another order than PostgreSQL's
    (RP-1322)."""
    assert _rows(_dsn(rust_pg), query) == rows


@pytest.mark.backlog_fixed("RP-1672")
def test_a_range_on_a_join_key_is_searched(rust_pg: Any) -> None:
    """With a range on a join key that has an index, a three-way join was
    not searched: it ran as written, and its rows came out in that order.
    Fixed by RP-1356's change (a side bounded on an indexed key is the Index
    Only Scan PostgreSQL hashes): the rows come out in PostgreSQL 15.20's
    order, as `backlog.py verify` found on snapshot PR #3495."""
    query = (
        "select e.a, k.a, k2.a from e join k on e.b = k.b join k k2 on k2.a = e.a "
        "where k2.a < 3 and k.a < 25"
    )
    assert _rows(_dsn(rust_pg), query) == [
        (1, 1, 1),
        (2, 2, 2),
        (1, 11, 1),
        (2, 12, 2),
        (1, 21, 1),
        (2, 22, 2),
    ]
