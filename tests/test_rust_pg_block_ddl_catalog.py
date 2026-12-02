"""A transaction block's DDL beside the committed catalog, as PostgreSQL 15.20 answers.

Once a block has written the catalog, its reads of a relation it has not
touched come from the shared caches, as PostgreSQL serves a relation its
transaction has not invalidated from the shared relation cache, and only its
own relations are read through its transaction (RP-1765). This pins what
that must not change:
- a committed table's unique index still refuses a duplicate inside the
  block;
- the block's own unique index refuses one too;
- an index another session commits while the block is open is listed and
  enforced in the block;
- the other session never sees the block's relations;
- a rollback leaves only the committed ones.

The answers were recorded on a throwaway PostgreSQL 15.20 cluster
(2026-12-02) after the same setup.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import psycopg
import pytest

from tests.test_rust_pgserver_slice import BINARY, _Server

pytestmark = pytest.mark.skipif(not BINARY.exists(), reason="secantusd-pg not built")

SETUP = [
    "CREATE TABLE bd_t1 (a int PRIMARY KEY)",
    "CREATE TABLE bd_t2 (a int)",
    "CREATE TABLE bd_t3 (a int)",
    # Each table written and listed once before the block, so what the
    # block reads of them can come from the shared caches.
    "INSERT INTO bd_t2 VALUES (0)",
    "INSERT INTO bd_t3 VALUES (0)",
    "SELECT * FROM pg_indexes WHERE tablename LIKE 'bd\\_%'",
]

INDEXES = "SELECT tablename, indexname FROM pg_indexes WHERE tablename LIKE 'bd\\_%' ORDER BY 1, 2"

COMMITTED = [("bd_t1", "bd_t1_pkey"), ("bd_t3", "bd_t3_u")]

#: (session, statement, PostgreSQL 15.20's answer): a status tag, a
#: SQLSTATE, or the rows.
STEPS: list[tuple[str, str, Any]] = [
    ("a", "BEGIN", "BEGIN"),
    ("a", "CREATE TABLE bd_n (a int PRIMARY KEY)", "CREATE TABLE"),
    ("a", "INSERT INTO bd_t1 VALUES (1)", "INSERT 0 1"),
    ("a", "SAVEPOINT s", "SAVEPOINT"),
    ("a", "INSERT INTO bd_t1 VALUES (1)", "ERR 23505"),
    ("a", "ROLLBACK TO s", "ROLLBACK"),
    ("a", "CREATE UNIQUE INDEX bd_t2_u ON bd_t2 (a)", "CREATE INDEX"),
    ("a", "INSERT INTO bd_t2 VALUES (5)", "INSERT 0 1"),
    ("a", "SAVEPOINT s2", "SAVEPOINT"),
    ("a", "INSERT INTO bd_t2 VALUES (5)", "ERR 23505"),
    ("a", "ROLLBACK TO s2", "ROLLBACK"),
    ("b", "CREATE UNIQUE INDEX bd_t3_u ON bd_t3 (a)", "CREATE INDEX"),
    (
        "a",
        INDEXES,
        [
            ("bd_n", "bd_n_pkey"),
            ("bd_t1", "bd_t1_pkey"),
            ("bd_t2", "bd_t2_u"),
            ("bd_t3", "bd_t3_u"),
        ],
    ),
    ("a", "INSERT INTO bd_t3 VALUES (7)", "INSERT 0 1"),
    ("a", "SAVEPOINT s3", "SAVEPOINT"),
    ("a", "INSERT INTO bd_t3 VALUES (7)", "ERR 23505"),
    ("a", "ROLLBACK TO s3", "ROLLBACK"),
    ("a", "CREATE TABLE bd_m (a int UNIQUE)", "CREATE TABLE"),
    ("b", INDEXES, COMMITTED),
    (
        "a",
        INDEXES,
        [
            ("bd_m", "bd_m_a_key"),
            ("bd_n", "bd_n_pkey"),
            ("bd_t1", "bd_t1_pkey"),
            ("bd_t2", "bd_t2_u"),
            ("bd_t3", "bd_t3_u"),
        ],
    ),
    ("a", "ROLLBACK", "ROLLBACK"),
    ("a", INDEXES, COMMITTED),
    ("b", INDEXES, COMMITTED),
    ("a", "INSERT INTO bd_t2 VALUES (5), (5)", "INSERT 0 2"),
    ("a", "SELECT count(*) FROM bd_t1", [(0,)]),
]


def _run(conn: psycopg.Connection, sql: str) -> Any:
    try:
        cur = conn.execute(sql)
    except psycopg.Error as e:
        return f"ERR {e.sqlstate}"
    return cur.fetchall() if cur.description else cur.statusmessage


def test_a_blocks_ddl_sees_the_committed_catalog_beside_its_own(tmp_path: Path) -> None:
    with _Server(tmp_path) as server, server.connect() as a, server.connect() as b:
        for sql in SETUP:
            a.execute(sql)
        sessions = {"a": a, "b": b}
        got = [(who, sql, _run(sessions[who], sql)) for who, sql, _ in STEPS]
        assert got == STEPS
