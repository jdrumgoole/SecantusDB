"""EXPLAIN EXECUTE explains the prepared statement's plan (RP-1594).

`explain (costs off) execute p(5)` was 0A000 `EXPLAIN of this statement is
not supported yet`. PostgreSQL's `ExplainExecuteQuery` finds the prepared
statement, evaluates its arguments against its parameters' types
(`EvaluateParams`, with their errors), and explains the query's plan for
them under the EXPLAIN's own options -- ANALYZE included, which runs it.
EXECUTE's wrong-count error now carries `EvaluateParams`' DETAIL too.

Each step runs in order on one connection; every answer was measured on a
private, freshly initdb'd PostgreSQL 15.20 cluster (`--locale=C.UTF-8`)
with `_SETUP`'s table (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1594_explain_execute"

_SETUP = [
    "create table e1594 (a int primary key, b int) with (autovacuum_enabled = off)",
    "insert into e1594 select g, g % 10 from generate_series(1, 1000) g",
    "analyze e1594",
]

STEPS = [
    ("prepare p(int) as select b from e1594 where a = $1", ["ok", "PREPARE"]),
    (
        "explain (costs off) execute p(5)",
        ["ok", [["Index Scan using e1594_pkey on e1594"], ["  Index Cond: (a = 5)"]]],
    ),
    (
        "explain execute p(5)",
        [
            "ok",
            [
                ["Index Scan using e1594_pkey on e1594  (cost=0.28..8.29 rows=1 width=4)"],
                ["  Index Cond: (a = 5)"],
            ],
        ],
    ),
    (
        "explain (verbose, costs off) execute p(5)",
        [
            "ok",
            [
                ["Index Scan using e1594_pkey on public.e1594"],
                ["  Output: b"],
                ["  Index Cond: (e1594.a = 5)"],
            ],
        ],
    ),
    (
        "explain (format json, costs off) execute p(5)",
        [
            "ok",
            [
                [
                    [
                        {
                            "Plan": {
                                "Alias": "e1594",
                                "Async Capable": False,
                                "Index Cond": "(a = 5)",
                                "Index Name": "e1594_pkey",
                                "Node Type": "Index Scan",
                                "Parallel Aware": False,
                                "Relation Name": "e1594",
                                "Scan Direction": "Forward",
                            }
                        }
                    ]
                ]
            ],
        ],
    ),
    (
        "explain (analyze, costs off, timing off, summary off) execute p(5)",
        [
            "ok",
            [
                ["Index Scan using e1594_pkey on e1594 (actual rows=1 loops=1)"],
                ["  Index Cond: (a = 5)"],
            ],
        ],
    ),
    ("prepare q(int) as select b from e1594 where b = $1", ["ok", "PREPARE"]),
    (
        "explain execute q(3)",
        ["ok", [["Seq Scan on e1594  (cost=0.00..17.50 rows=100 width=4)"], ["  Filter: (b = 3)"]]],
    ),
    ("prepare r as select count(*) from e1594", ["ok", "PREPARE"]),
    (
        "explain execute r",
        [
            "ok",
            [
                ["Aggregate  (cost=17.50..17.51 rows=1 width=8)"],
                ["  ->  Seq Scan on e1594  (cost=0.00..15.00 rows=1000 width=0)"],
            ],
        ],
    ),
    ("prepare u(int) as update e1594 set b = b where a = $1", ["ok", "PREPARE"]),
    (
        "explain (costs off) execute u(4)",
        [
            "ok",
            [
                ["Update on e1594"],
                ["  ->  Index Scan using e1594_pkey on e1594"],
                ["        Index Cond: (a = 4)"],
            ],
        ],
    ),
    ("prepare i(int, int) as insert into e1594 values ($1, $2)", ["ok", "PREPARE"]),
    ("explain (costs off) execute i(5000, 1)", ["ok", [["Insert on e1594"], ["  ->  Result"]]]),
    ("prepare s(text) as select b from e1594 where a::text = $1", ["ok", "PREPARE"]),
    (
        "explain (costs off) execute s('7')",
        ["ok", [["Seq Scan on e1594"], ["  Filter: ((a)::text = '7'::text)"]]],
    ),
    ("prepare n2(int) as select b from e1594 where a = $1", ["ok", "PREPARE"]),
    ("explain (costs off) execute n2(null)", ["ok", [["Result"], ["  One-Time Filter: false"]]]),
    (
        "explain (costs off, verbose) execute n2(3 + 4)",
        [
            "ok",
            [
                ["Index Scan using e1594_pkey on public.e1594"],
                ["  Output: b"],
                ["  Index Cond: (e1594.a = 7)"],
            ],
        ],
    ),
    (
        "explain (costs off) execute nosuch(1)",
        ["err", "26000", 'prepared statement "nosuch" does not exist', None],
    ),
    (
        "explain (costs off) execute p(1, 2)",
        [
            "err",
            "42601",
            'wrong number of parameters for prepared statement "p"',
            "Expected 1 parameters but got 2.",
        ],
    ),
    (
        "execute p(1, 2)",
        [
            "err",
            "42601",
            'wrong number of parameters for prepared statement "p"',
            "Expected 1 parameters but got 2.",
        ],
    ),
    (
        "explain (costs off) execute p('x')",
        ["err", "22P02", 'invalid input syntax for type integer: "x"', None],
    ),
    ("deallocate p", ["ok", "DEALLOCATE"]),
    ("explain execute p(5)", ["err", "26000", 'prepared statement "p" does not exist', None]),
]


def _answer(c: psycopg.Connection, sql: str) -> list[object]:
    try:
        cur = c.execute(sql)
        return ["ok", [list(r) for r in cur.fetchall()] if cur.description else cur.statusmessage]
    except psycopg.Error as e:
        d = e.diag
        return ["err", e.sqlstate, d.message_primary, d.message_detail]


@pytest.fixture(scope="module")
def answers(rust_pg: object) -> Iterator[list[list[object]]]:
    dsn = _dsn(rust_pg)
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")
        admin.execute(f"create database {_DB}")
    with psycopg.connect(f"{dsn} dbname={_DB}", autocommit=True) as c:
        for s in _SETUP:
            c.execute(s)
        yield [_answer(c, step) for step, _ in STEPS]


@pytest.mark.backlog_fixed("RP-1594")
@pytest.mark.parametrize("index", range(len(STEPS)), ids=[s for s, _ in STEPS])
def test_explain_execute_answers_as_postgresql(index: int, answers: list[list[object]]) -> None:
    """PostgreSQL 15.20's answer to each step, in order."""
    assert answers[index] == STEPS[index][1]
