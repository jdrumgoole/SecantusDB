"""Found while working RP-1397 (a range constructor on the search path).

Each scenario's statements run in one autocommit connection and clean up
after themselves. An answer is the rows for a query, the command tag for a
statement that returns none, or `(sqlstate, message, position)` for an
error. The expected answers were measured on a private PostgreSQL 15.20
cluster.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_found_rp1222 import check


@pytest.mark.backlog_fixed("RP-1932")
def test_unknown_function_over_a_user_range_constructor(rust_pg: Any) -> None:
    """An unknown function over a user range's constructor was reported as the unknown one."""
    check(
        rust_pg,
        [
            ("create type r97x as range (subtype = int4)", "CREATE TYPE"),
            (
                "select nosuch97x(r97x(1, 3))",
                ("42883", "function nosuch97x(r97x) does not exist", "8"),
            ),
            (
                "select nosuch97x(int4range(1, 3))",
                ("42883", "function nosuch97x(int4range) does not exist", "8"),
            ),
            ("drop type r97x", "DROP TYPE"),
        ],
    )
