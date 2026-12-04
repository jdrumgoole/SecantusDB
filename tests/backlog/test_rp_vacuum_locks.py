"""RP-1991: VACUUM and ANALYZE take SHARE UPDATE EXCLUSIVE on each table
they process, as PostgreSQL's `vacuum_rel` / `analyze_rel` do, and an
autovacuum worker holds it through its work. They took no lock at all: a
DROP ran from under an open ANALYZE, and against an autovacuum worker's
writes the DROP's own failed with a write conflict -- an autocommit
`DROP TABLE` answering 40001 (PR #3525's CI run 47271650028), where
PostgreSQL's waits and, after `deadlock_timeout`, cancels the worker.

Measured on a fresh private PostgreSQL 15.20 cluster (2026-12-04): the
session that ran `ANALYZE t` in an open block holds
`ShareUpdateExclusiveLock` on `t`; another session's autocommit
`DROP TABLE t` waits until that block commits, then succeeds.
"""

from __future__ import annotations

import threading
import time
from typing import Any

import psycopg
import pytest


def _drop_behind(rust_pg: Any, hold: str) -> tuple[list[str], bool, str]:
    """`hold` in an open block on one connection, an autocommit DROP of the
    table on another: the block's lock modes, whether the DROP was still
    waiting 0.8 s later, and how it ended once the block committed."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        a.execute("drop table if exists rp1991_t")
        a.execute("create table rp1991_t (x int)")
        a.execute("insert into rp1991_t select generate_series(1, 1000)")
        a.execute("begin")
        a.execute(hold)
        res: dict[str, str] = {}

        def drop() -> None:
            try:
                b.execute("drop table rp1991_t")
                res["r"] = "ok"
            except psycopg.Error as e:
                res["r"] = str(e.sqlstate)

        th = threading.Thread(target=drop)
        th.start()
        time.sleep(0.8)
        waiting = th.is_alive()
        modes = [
            r[0]
            for r in a.execute(
                "select mode from pg_locks where relation = 'rp1991_t'::regclass"
                " and pid = pg_backend_pid() order by mode"
            ).fetchall()
        ]
        a.execute("commit")
        th.join(30)
        return modes, waiting, res.get("r", "still waiting")


@pytest.mark.backlog_fixed("RP-1991")
def test_a_drop_waits_for_an_open_analyze(rust_pg: Any) -> None:
    assert _drop_behind(rust_pg, "analyze rp1991_t") == (
        ["ShareUpdateExclusiveLock"],
        True,
        "ok",
    )
