"""A join on an expression of its columns, planned and run as PostgreSQL's.

PostgreSQL hashes or merges a join on any expression of one side's columns
equal to an expression of the other's: the key is computed once for each
row, then the rows are hashed or merged on it. This server's planner does
not take an expression over two relations as a hash clause, and its merge
join on expression keys compares every pair of rows.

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
            "analyze e",
            "analyze g2",
            "analyze zs",
            "analyze s6",
            "analyze t6",
        ):
            c.execute(s)
        yield c


@pytest.mark.backlog("RP-2129")
def test_an_expression_over_two_relations_is_a_hash_clause(keyed: Any) -> None:
    """`zs.a = (e.a + g2.a) % 1000` is a hash clause once `e` and `g2` are
    joined (`hash_inner_and_outer`): PostgreSQL 15.20 hashes `zs` on it.
    This server keeps it as a nested loop's Join Filter, comparing all
    400,000 rows of the lower join with every row of `zs` (212 s in a
    debug build)."""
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


@pytest.mark.backlog("RP-2130")
def test_a_merge_join_on_expression_keys_merges(keyed: Any) -> None:
    """A Merge Join on `s6.a % 200 = t6.a % 200`, PostgreSQL 15.20's plan
    and this server's, sorts each side once on its key and merges them:
    1,800 rows of 600 by 600 in milliseconds. This server evaluates the
    condition for every pair of rows, quadratic in the sides (13.6 s for
    500 by 500 in a debug build, 220 s for 2,000 by 2,000), so it does not
    finish inside the 3 s this allows: ample for a merge in any build."""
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
