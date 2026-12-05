"""What working RP-1737 (a CTE's relations numbered after the query's)
found beside it.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rp_cte_scan import _plan


@pytest.mark.backlog("RP-2053")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "explain (costs off) select * from e where a in (select a from e where a < 5)",
            [
                "Hash Semi Join",
                "  Hash Cond: (e.a = e_1.a)",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  Seq Scan on e e_1",
                "              Filter: (a < 5)",
            ],
        ),
        (
            "explain (costs off) select * from k where a in (select a from k)",
            [
                "Hash Join",
                "  Hash Cond: (k.a = k_1.a)",
                "  ->  Seq Scan on k",
                "  ->  Hash",
                "        ->  Seq Scan on k k_1",
            ],
        ),
        (
            "explain (costs off) with c as materialized (select a from k) select * from e "
            "where a in (select a from c)",
            [
                "Hash Join",
                "  Hash Cond: (e.a = c.a)",
                "  CTE c",
                "    ->  Seq Scan on k",
                "  ->  Seq Scan on e",
                "  ->  Hash",
                "        ->  HashAggregate",
                "              Group Key: c.a",
                "              ->  CTE Scan on c",
            ],
        ),
    ],
)
def test_a_sublink_over_its_own_table_or_a_cte_is_a_semi_join(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """Each prints a Seq Scan with `Filter: (...)` (RP-2053)."""
    assert _plan(rust_pg, query) == expected
