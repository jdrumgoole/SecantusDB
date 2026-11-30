"""RP-1521: a join of set-returning functions runs in FROM order.

PostgreSQL 15.20 sizes `generate_series` through its support function and
puts the smaller side of the join outermost; this server nests the FROM
items in the order written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import pg_answer


@pytest.mark.backlog("RP-1521")
def test_a_join_of_two_functions_puts_the_smaller_outermost(pg: Any) -> None:
    """PostgreSQL 15.20 (private cluster, 2026-11-30): a Nested Loop over
    `d` (2 rows) with `i` (3 rows) inner, so `d` changes slowest. Written
    with the smaller side first, both orders agree, which the second query
    pins."""
    got = pg_answer(pg, "select i, d from generate_series(1, 3) i, generate_series(1, 2) d")
    assert got == ("ok", [(1, 1), (2, 1), (3, 1), (1, 2), (2, 2), (3, 2)])
    got = pg_answer(pg, "select i, d from generate_series(1, 2) i, generate_series(1, 3) d")
    assert got == ("ok", [(1, 1), (1, 2), (1, 3), (2, 1), (2, 2), (2, 3)])
