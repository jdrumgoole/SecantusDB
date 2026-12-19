"""A join on an expression of its columns, planned and run as PostgreSQL's.

PostgreSQL hashes or merges a join on any expression of one side's columns
equal to an expression of the other's: the key is computed once for each
row, then the rows are hashed or merged on it. This server's streamed join
on expression keys compared every pair of rows until RP-2130, and its
EXPLAIN drew one over a joined side as a nested loop's Join Filter until
part of RP-2129. The rest of that item stays open: the join order search
does not weigh such a clause, and such a chain is not priced.

Measured on a private PostgreSQL 15.20 cluster (`initdb --locale=C`), whose
tables are made as these tests make them.
"""

from __future__ import annotations

import time
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def keyed(tmp_path_factory: pytest.TempPathFactory) -> Iterator[psycopg.Connection]:
    """A server of this module's own, with its tables made and analysed."""
    from tests.test_rust_pgserver_slice import _Server

    store: Path = tmp_path_factory.mktemp("expression-join-keys")
    with (
        _Server(store / "rust-pg") as server,
        psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c,
    ):
        for s in (
            "create table e (a int, b text)",
            "insert into e select g, 'v' || (g % 10) from generate_series(1, 2000) g",
            "create table g2 (a int, b text)",
            "insert into g2 select g, 'v' || (g % 10) from generate_series(1, 2000) g",
            "create table zs (a int, b text)",
            "insert into zs select g, 'x' from generate_series(1, 10) g",
            "create table s6 (a int, b text)",
            "insert into s6 select g, 'v' from generate_series(1, 600) g",
            "create table t6 (a int, b text)",
            "insert into t6 select g, 'v' from generate_series(1, 600) g",
            "create table n1 (a int, b text)",
            "insert into n1 values (1, 'x'), (null, 'y'), (0, 'z'), (5, null), (7, 'x')",
            "create table n0 (a int, b text)",
            "analyze e",
            "analyze g2",
            "analyze zs",
            "analyze s6",
            "analyze t6",
            "analyze n1",
            "analyze n0",
        ):
            c.execute(s)
        yield c


@pytest.mark.backlog_fixed("RP-2129")
def test_an_expression_over_two_relations_is_a_hash_clause(keyed: Any) -> None:
    """`zs.a = (e.a + g2.a) % 1000` is a hash clause once `e` and `g2` are
    joined (`hash_inner_and_outer`): PostgreSQL 15.20 hashes `zs` on it,
    as this server runs it."""
    plan = [
        r[0]
        for r in keyed.execute(
            "explain (costs off) select count(*) from e join g2 on e.b = g2.b"
            " join zs on zs.a = (e.a + g2.a) % 1000"
        )
    ]
    assert plan == [
        "Aggregate",
        "  ->  Hash Join",
        "        Hash Cond: (((e.a + g2.a) % 1000) = zs.a)",
        "        ->  Hash Join",
        "              Hash Cond: (e.b = g2.b)",
        "              ->  Seq Scan on e",
        "              ->  Hash",
        "                    ->  Seq Scan on g2",
        "        ->  Hash",
        "              ->  Seq Scan on zs",
    ]


@pytest.mark.backlog_fixed("RP-2129")
def test_a_left_join_on_an_expression_over_two_relations_is_hashed(keyed: Any) -> None:
    """A LEFT join on the same clause is a Hash Left Join on it."""
    plan = [
        r[0]
        for r in keyed.execute(
            "explain (costs off) select e.a from e join g2 on e.b = g2.b"
            " left join zs on zs.a = (e.a + g2.a) % 1000"
        )
    ]
    assert plan == [
        "Hash Left Join",
        "  Hash Cond: (((e.a + g2.a) % 1000) = zs.a)",
        "  ->  Hash Join",
        "        Hash Cond: (e.b = g2.b)",
        "        ->  Seq Scan on e",
        "        ->  Hash",
        "              ->  Seq Scan on g2",
        "  ->  Hash",
        "        ->  Seq Scan on zs",
    ]


@pytest.mark.backlog("RP-2129")
def test_a_clause_on_an_expression_of_one_relation_reorders_the_chain(keyed: Any) -> None:
    """`zs.b = g2.b || 'x'` reads `g2` alone: PostgreSQL 15.20's join search
    joins `zs` and `g2` on it first (100 rows estimated), then `e`. This
    server keeps the written order, `e` and `g2` (400,000 rows) first."""
    plan = [
        r[0]
        for r in keyed.execute(
            "explain (costs off) select count(*) from e join g2 on e.b = g2.b"
            " join zs on zs.b = g2.b || 'x'"
        )
    ]
    assert plan == [
        "Aggregate",
        "  ->  Hash Join",
        "        Hash Cond: (e.b = g2.b)",
        "        ->  Seq Scan on e",
        "        ->  Hash",
        "              ->  Hash Join",
        "                    Hash Cond: (zs.b = (g2.b || 'x'::text))",
        "                    ->  Seq Scan on zs",
        "                    ->  Hash",
        "                          ->  Seq Scan on g2",
    ]


@pytest.mark.backlog("RP-2129")
def test_a_hash_join_on_an_expression_over_a_join_is_priced(keyed: Any) -> None:
    """PostgreSQL 15.20's costs; this server prints every one as zero."""
    plan = [
        r[0]
        for r in keyed.execute(
            "explain select count(*) from e join g2 on e.b = g2.b"
            " join zs on zs.a = (e.a + g2.a) % 1000"
        )
    ]
    assert plan == [
        "Aggregate  (cost=7339.23..7339.24 rows=1 width=8)",
        "  ->  Hash Join  (cost=55.23..7289.23 rows=20000 width=0)",
        "        Hash Cond: (((e.a + g2.a) % 1000) = zs.a)",
        "        ->  Hash Join  (cost=54.00..4588.00 rows=400000 width=8)",
        "              Hash Cond: (e.b = g2.b)",
        "              ->  Seq Scan on e  (cost=0.00..29.00 rows=2000 width=7)",
        "              ->  Hash  (cost=29.00..29.00 rows=2000 width=7)",
        "                    ->  Seq Scan on g2  (cost=0.00..29.00 rows=2000 width=7)",
        "        ->  Hash  (cost=1.10..1.10 rows=10 width=4)",
        "              ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=4)",
    ]


@pytest.mark.backlog_fixed("RP-2130")
def test_a_merge_join_on_expression_keys_merges(keyed: Any) -> None:
    """A Merge Join on `s6.a % 200 = t6.a % 200`, PostgreSQL 15.20's plan
    and this server's, sorts each side once on its key and merges them:
    1,800 rows of 600 by 600 in milliseconds. This server evaluated the
    condition for every pair of rows, quadratic in the sides (13.6 s for
    500 by 500 in a debug build, 220 s for 2,000 by 2,000), and did not
    finish inside the 3 s this allows. Each row's key is now computed once
    (2,000 by 2,000 in 1.1 s in a debug build)."""
    keyed.execute("set statement_timeout = '3s'")
    try:
        started = time.monotonic()
        try:
            answer: Any = keyed.execute(
                "select count(*) from s6 join t6 on s6.a % 200 = t6.a % 200"
            ).fetchall()
        except psycopg.Error as e:
            answer = (e.sqlstate, str(e).splitlines()[0])
        elapsed = time.monotonic() - started
    finally:
        keyed.execute("reset statement_timeout")
    assert answer == [(1800,)], f"after {elapsed:.1f}s"


@pytest.mark.backlog_fixed("RP-2130")
def test_an_outer_join_keys_its_rows_over_an_empty_side(keyed: Any) -> None:
    """A LEFT join on `10 / n1.a = n0.a` over an empty `n0` is 22012 on
    PostgreSQL 15.20: its Hash Left Join computes each outer row's key to
    emit it, and `n1` holds a 0. This server's nested loop compared no pair
    and counted 5 rows. An inner join ends at the empty side on both."""
    answers = []
    for q in (
        "select count(*) from n1 left join n0 on 10 / n1.a = n0.a",
        "select count(*) from n1 join n0 on 10 / n1.a = n0.a",
    ):
        try:
            answers.append(keyed.execute(q).fetchall())
        except psycopg.Error as e:
            answers.append((e.sqlstate, str(e).splitlines()[0]))
    assert answers == [("22012", "division by zero"), [(0,)]]
