"""What working RP-1778 (EXPLAIN ANALYZE's counts for a volatile Filter
under a Limit) found: a per-row WHERE evaluated past the LIMIT, and a
volatile Filter left unpriced.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), over `test_rp_explain_costs.py`'s
`_ANALYSED` tables (`e` and `k`, 1,000 rows each, analysed).
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_explain_costs import _ANALYSED, fresh_db, run


@pytest.mark.backlog_fixed("RP-2112")
@pytest.mark.parametrize(
    ("setup", "query", "expected"),
    [
        # Row 5 would divide by zero; the Limit has its rows first.
        ([], "select a from e where 10 / (5 - a) > 0 limit 2", ["1", "2"]),
        ([], "select a from e where 10 / (5 - a) > 0 offset 1 limit 1", ["2"]),
        # The sequence advances once a row the qual was evaluated for.
        (
            [
                "create sequence q",
                "select a from e where nextval('q') > 0 limit 3",
            ],
            "select currval('q')",
            ["3"],
        ),
    ],
)
def test_a_per_row_where_stops_at_the_limit(
    setup: list[str], query: str, expected: list[str], rust_pg: Any
) -> None:
    """A WHERE that does not lower to a document filter was evaluated for
    every row before the LIMIT took its rows, so an error behind them was
    raised (22012) and a volatile call made 1,000 times (RP-2112)."""
    assert run(fresh_db(_dsn(rust_pg)), _ANALYSED + setup, query) == expected


@pytest.mark.backlog_fixed("RP-2113")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain select * from e where random() < 2",
            [
                "Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
                "  Filter: (random() < '2'::double precision)",
            ],
        ),
        (
            "explain (costs off) select * from e where a % 3 = 0 and random() < 2",
            [
                "Seq Scan on e",
                "  Filter: ((random() < '2'::double precision) AND ((a % 3) = 0))",
            ],
        ),
    ],
)
def test_a_volatile_filter_is_priced(query: str, expected: list[str], rust_pg: Any) -> None:
    """A volatile call's comparison is priced, `DEFAULT_INEQ_SEL` with no
    statistics, and printed before an equality its class regenerates
    (RP-2113)."""
    assert run(fresh_db(_dsn(rust_pg)), _ANALYSED, query) == expected
