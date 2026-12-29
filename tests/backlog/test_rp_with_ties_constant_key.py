"""Under WITH TIES a pseudoconstant ORDER BY key is dropped too (RP-2071):
`make_pathkeys_for_sortclauses` leaves a constant's pathkey out
(`pathkey_is_redundant`, `ec_has_const`) whatever the LIMIT, so the Sort
is by the other keys or there is none. The Limit still finds its ties by
the whole sort clause (`create_limit_plan`'s `uniqColIdx`, from
`parse->sortClause`); a constant is equal on every row, so the ties are
the same, and with no other key every row ties.

Every answer here was measured on a private PostgreSQL 15.20 cluster
(`initdb --no-locale -E UTF8`), the setup run as written.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_explain_costs import fresh_db, run

_SETUP = [
    "create table w71 (a int, b text)",
    "insert into w71 values (3, 'x'), (1, 'y'), (2, 'x'), (1, 'z'), (null, 'y'), (2, 'w')",
    "analyze w71",
]


def _rows(rust_pg: Any, query: str) -> list[tuple[Any, ...]]:
    with psycopg.connect(fresh_db(_dsn(rust_pg))) as c:
        try:
            for s in _SETUP:
                c.execute(s)
            return list(c.execute(query).fetchall())
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-2071")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            ("explain (costs off) select a from w71 order by 1 + 1 fetch first 1 rows with ties"),
            ["Limit", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, (select 1) as x from w71 order by x fetch "
                "first 1 rows with ties"
            ),
            ["Limit", "  InitPlan 1 (returns $0)", "    ->  Result", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, 1 as x from w71 order by a, x fetch first 2 "
                "rows with ties"
            ),
            ["Limit", "  ->  Sort", "        Sort Key: a", "        ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, 1 as x from w71 order by x fetch first 0 rows "
                "with ties"
            ),
            ["Limit", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, 1 as x from w71 order by x fetch first 1 rows "
                "with ties"
            ),
            ["Limit", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, 1 as x from w71 order by x offset 2 rows "
                "fetch first 1 rows with ties"
            ),
            ["Limit", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, 1 as x from w71 order by x, a fetch first 2 "
                "rows with ties"
            ),
            ["Limit", "  ->  Sort", "        Sort Key: a", "        ->  Seq Scan on w71"],
        ),
        (
            ("explain (costs off) select a, 1 from w71 order by 2 fetch first 1 rows with ties"),
            ["Limit", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, b, 'q' as x from w71 order by x, b desc fetch "
                "first 1 rows with ties"
            ),
            ["Limit", "  ->  Sort", "        Sort Key: b DESC", "        ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, now() as x from w71 order by x fetch first 1 "
                "rows with ties"
            ),
            ["Limit", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, null::int as x from w71 order by x fetch "
                "first 1 rows with ties"
            ),
            ["Limit", "  ->  Seq Scan on w71"],
        ),
        (
            (
                "explain (costs off) select a, random() as x from w71 order by x fetch first "
                "1 rows with ties"
            ),
            ["Limit", "  ->  Sort", "        Sort Key: (random())", "        ->  Seq Scan on w71"],
        ),
        (
            "explain (verbose, costs off) select *, 1 as x from w71 order by a limit 1",
            [
                "Limit",
                "  Output: a, b, 1",
                "  ->  Sort",
                "        Output: a, b, 1",
                "        Sort Key: w71.a",
                "        ->  Seq Scan on public.w71",
                "              Output: a, b, 1",
            ],
        ),
        (
            "explain (verbose, costs off) select a, 1 as x from w71 order by a limit 2",
            [
                "Limit",
                "  Output: a, 1",
                "  ->  Sort",
                "        Output: a, 1",
                "        Sort Key: w71.a",
                "        ->  Seq Scan on public.w71",
                "              Output: a, 1",
            ],
        ),
        (
            (
                "explain (verbose, costs off) select a, 1 as x from w71 order by x fetch "
                "first 1 rows with ties"
            ),
            ["Limit", "  Output: a, 1", "  ->  Seq Scan on public.w71", "        Output: a, 1"],
        ),
        (
            (
                "explain (verbose, costs off) select a, 1 as x from w71 order by x, a fetch "
                "first 2 rows with ties"
            ),
            [
                "Limit",
                "  Output: a, 1",
                "  ->  Sort",
                "        Output: a, 1",
                "        Sort Key: w71.a",
                "        ->  Seq Scan on public.w71",
                "              Output: a, 1",
            ],
        ),
        (
            (
                "explain (verbose, costs off) select a, b, 'q' as x from w71 order by x, b "
                "fetch first 1 rows with ties"
            ),
            [
                "Limit",
                "  Output: a, b, 'q'::text",
                "  ->  Sort",
                "        Output: a, b, 'q'::text",
                "        Sort Key: w71.b",
                "        ->  Seq Scan on public.w71",
                "              Output: a, b, 'q'::text",
            ],
        ),
        (
            (
                "explain (verbose, costs off) select a, (select 1) as x, 1 as y from w71 "
                "order by a limit 2"
            ),
            [
                "Limit",
                "  Output: w71.a, ($0), 1",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
                "  ->  Sort",
                "        Output: w71.a, ($0), 1",
                "        Sort Key: w71.a",
                "        ->  Seq Scan on public.w71",
                "              Output: w71.a, $0, 1",
            ],
        ),
        (
            (
                "explain (verbose, costs off) select a, (select 1) + 1 as x from w71 order by a "
                "fetch first 2 rows with ties"
            ),
            [
                "Limit",
                "  Output: w71.a, (($0 + 1))",
                "  InitPlan 1 (returns $0)",
                "    ->  Result",
                "          Output: 1",
                "  ->  Sort",
                "        Output: w71.a, (($0 + 1))",
                "        Sort Key: w71.a",
                "        ->  Seq Scan on public.w71",
                "              Output: w71.a, ($0 + 1)",
            ],
        ),
        (
            (
                "explain (verbose, costs off) select a, true as x from w71 order by a for "
                "update limit 1"
            ),
            [
                "Limit",
                "  Output: a, true, ctid",
                "  ->  LockRows",
                "        Output: a, true, ctid",
                "        ->  Sort",
                "              Output: a, true, ctid",
                "              Sort Key: w71.a",
                "              ->  Seq Scan on public.w71",
                "                    Output: a, true, ctid",
            ],
        ),
    ],
)
def test_a_constant_key_under_with_ties_is_not_sorted(
    query: str, expected: list[str], rust_pg: Any
) -> None:
    """A Sort by the other keys, or none; a volatile key is sorted."""
    assert run(fresh_db(_dsn(rust_pg)), _SETUP, query) == expected


@pytest.mark.backlog_fixed("RP-2071")
@pytest.mark.parametrize(
    ("query", "expected"),
    [
        (
            "select a from w71 order by 1 + 1 fetch first 3 rows with ties",
            [(3,), (1,), (2,), (1,), (None,), (2,)],
        ),
        (
            "select a, (select 1) as x from w71 order by x fetch first 1 rows with ties",
            [(3, 1), (1, 1), (2, 1), (1, 1), (None, 1), (2, 1)],
        ),
        ("select a, 1 as x from w71 order by x fetch first 0 rows with ties", []),
        (
            "select a, 1 as x from w71 order by x fetch first 1 rows with ties",
            [(3, 1), (1, 1), (2, 1), (1, 1), (None, 1), (2, 1)],
        ),
        (
            ("select a, 1 as x from w71 order by x offset 2 rows fetch first 1 rows with ties"),
            [(2, 1), (1, 1), (None, 1), (2, 1)],
        ),
        ("select a, 1 as x from w71 order by x, a desc fetch first 1 rows with ties", [(None, 1)]),
        ("select a, 1 as x from w71 order by x, a fetch first 2 rows with ties", [(1, 1), (1, 1)]),
        (
            ("select a, 2 from w71 order by 2 desc, a nulls first fetch first 1 rows with ties"),
            [(None, 2)],
        ),
        (
            "select a, b, 'q' as x from w71 order by x, b fetch first 1 rows with ties",
            [(2, "w", "q")],
        ),
        (
            "select a, null::int as x from w71 order by x fetch first 2 rows with ties",
            [(3, None), (1, None), (2, None), (1, None), (None, None), (2, None)],
        ),
        (
            ("select b, 1 as x from w71 order by x, b offset 1 rows fetch first 1 rows with ties"),
            [("x", 1), ("x", 1)],
        ),
    ],
)
def test_the_ties_are_found_by_the_whole_sort_clause(
    query: str, expected: list[tuple[Any, ...]], rust_pg: Any
) -> None:
    """The rows PostgreSQL returns, ties and order."""
    assert _rows(rust_pg, query) == expected
