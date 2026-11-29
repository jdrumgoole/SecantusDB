"""Gap tests of divergences found while working RP-1070 (EXPLAIN over an
indexed `=` ANDed with a filter), on a `char(5)` column:

- An `IN` list's array was printed as `ARRAY['x1'::bpchar, ...]` where
  `eval_const_expressions` folds it to one array constant,
  `'{x1,x2}'::bpchar[]` (RP-1311, fixed).
- An `ARRAY[...]::bpchar[]` written as such is still printed unfolded,
  `(ARRAY['x1'::text, 'x2'::text])::bpchar[]` (RP-1312).
- A range against a constant with trailing blanks is estimated from the
  constant trimmed, where `convert_string_datum` reads the datum as
  written: 981 rows where 15.20 estimates 982 (RP-1313).

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8
(2026-11-29) over the same 2,000 analysed rows.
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


def _plans(dsn: str, queries: list[str]) -> list[list[str]]:
    t = f"cr_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (c char(5), b int)")
        try:
            c.execute(f"insert into {t} select 'x'||i, i from generate_series(1, 2000) i")
            c.execute(f"analyze {t}")
            return [
                [r[0] for r in c.execute(f"explain {q.format(t=t)}").fetchall()] for q in queries
            ]
        finally:
            c.execute(f"drop table {t}")


@pytest.mark.backlog_fixed("RP-1311")
def test_explain_folds_a_bpchar_in_list(dsn: str) -> None:
    """A `char(n)` column's `IN` / `NOT IN` list was folded to one array
    constant, its blanks and NULLs printed as `array_out` prints them."""
    plans = _plans(
        dsn,
        [
            "select b from {t} where c in ('x1','x2 ')",
            "select b from {t} where c not in ('x1','x2')",
            "(costs off) select b from {t} where c in ('x1', null)",
        ],
    )
    # 15.20.
    assert [p[1:] for p in plans] == [
        ["  Filter: (c = ANY ('{x1,\"x2 \"}'::bpchar[]))"],
        ["  Filter: (c <> ALL ('{x1,x2}'::bpchar[]))"],
        ["  Filter: (c = ANY ('{x1,NULL}'::bpchar[]))"],
    ]
    assert plans[0][0].endswith("(cost=0.00..36.00 rows=2 width=4)")
    assert plans[1][0].endswith("(cost=0.00..36.00 rows=1998 width=4)")


@pytest.mark.backlog("RP-1312")
def test_explain_folds_an_array_cast_to_bpchar(dsn: str) -> None:
    """`= any(array[...]::bpchar[])` is one array constant once folded."""
    [plan] = _plans(dsn, ["select b from {t} where c = any(array['x1','x2']::bpchar[])"])
    # 15.20.
    assert plan[1:] == ["  Filter: (c = ANY ('{x1,x2}'::bpchar[]))"]


@pytest.mark.backlog("RP-1313")
def test_range_estimate_reads_the_constant_as_written(dsn: str) -> None:
    """The constant's trailing blanks place it in its histogram bin."""
    [plan] = _plans(dsn, ["select b from {t} where c >= 'x19  '"])
    # 15.20.
    assert plan == [
        plan[0].split("  (")[0] + "  (cost=0.00..36.00 rows=982 width=4)",
        "  Filter: (c >= 'x19  '::bpchar)",
    ]
