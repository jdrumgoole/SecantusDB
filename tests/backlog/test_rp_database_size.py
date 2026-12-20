"""`pg_database_size` of a database other than the one connected to.

Measured on PostgreSQL 15.20 (a private cluster, 2026-12-04).
"""

from __future__ import annotations

from typing import Any

import pytest


@pytest.mark.backlog_fixed("RP-2004")
def test_another_database_has_its_own_size(rust_pg: Any) -> None:
    """Each database's size is its own directory's: a table written in the
    current database does not move `template0`'s. Here every database
    answered the current one's size."""
    with rust_pg.connect() as conn:
        conn.autocommit = True
        conn.execute("create table dbsize_t (a int, b text)")
        conn.execute(
            "insert into dbsize_t select g, repeat('x', 100) from generate_series(1, 2000) g"
        )
        row = conn.execute(
            "select pg_database_size(current_database()) > pg_database_size('template0')"
        ).fetchone()
        conn.execute("drop table dbsize_t")
    assert row == (True,)


@pytest.mark.backlog_fixed("RP-2004")
def test_a_table_in_another_database_moves_only_its_size(rust_pg: Any) -> None:
    """A table written in a second database grows that database's size, read
    from the first, and leaves the connected database's alone."""
    with rust_pg.connect() as conn:
        conn.autocommit = True
        conn.execute("create database dbsize_other")
        try:
            before_here = conn.execute("select pg_database_size(current_database())").fetchone()
            before = conn.execute("select pg_database_size('dbsize_other')").fetchone()
            with rust_pg.connect(dbname="dbsize_other") as other:
                other.autocommit = True
                other.execute("create table t (a int, b text)")
                other.execute(
                    "insert into t select g, repeat('x', 100) from generate_series(1, 2000) g"
                )
            after = conn.execute("select pg_database_size('dbsize_other')").fetchone()
            after_here = conn.execute("select pg_database_size(current_database())").fetchone()
        finally:
            conn.execute("drop database dbsize_other")
    assert after[0] > before[0]
    assert after_here == before_here
