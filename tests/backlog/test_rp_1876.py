"""RP-1876 (in part): the oid counter is PostgreSQL's `nextOid`, kept in
memory and written to the store once for every 8192 oids
(`VAR_OID_PREFETCH`), not twice for every oid. Each write is a commit that
syncs the log, so every `CREATE TABLE` waited on the disk four times for its
oids alone, inside a transaction block too (strace on CI's runner, the
never-merged `rp-1876-diag`, 2026-12-04: 32 of a block's 161 syncs for 8
tables).

A clean shutdown records the exact next oid, as PostgreSQL's shutdown
checkpoint does (`CreateCheckPoint`: `nextOid` without the prefetch), so a
restart skips none; only a crash skips the rest of a reservation.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from tests.test_rust_pgserver_slice import _Server


def _oid(conn, table: str) -> int:
    return conn.execute(f"select '{table}'::regclass::oid::int8").fetchone()[0]


@pytest.mark.backlog_fixed("RP-1876")
def test_a_clean_restart_skips_no_oid(tmp_path: Path) -> None:
    """Two tables created one after the other are as far apart in oids
    with a clean restart between them as without one."""
    with _Server(tmp_path) as server, server.connect() as c:
        c.execute("create table rp1876_a (x int)")
        c.execute("create table rp1876_b (x int)")
        c.execute("create table rp1876_c (x int)")
        step = _oid(c, "rp1876_b") - _oid(c, "rp1876_a")
        assert _oid(c, "rp1876_c") - _oid(c, "rp1876_b") == step
    with _Server(tmp_path) as server, server.connect() as c:
        c.execute("create table rp1876_d (x int)")
        assert _oid(c, "rp1876_d") - _oid(c, "rp1876_c") == step

