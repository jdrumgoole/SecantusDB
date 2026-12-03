"""What working RP-1140 (a table's TOAST table) found:

- a TOAST table is in `pg_class` but cannot be named: its oid prints as a
  number through `regclass`, `to_regclass('pg_toast.pg_toast_<oid>')` is
  NULL, and a superuser's `select count(*) from pg_toast.pg_toast_<oid>`
  is 42P01 (RP-1845);
- RENAME TABLE re-minted the oids of the table's indexes and TOAST table,
  dropped its unique constraint from the catalogs and renamed a primary
  key named for the table (RP-1846).

Measured on a private PostgreSQL 15.20 cluster (`initdb -U postgres
--locale=C -E UTF8`).
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.mark.backlog("RP-1845")
def test_a_toast_table_is_named_by_regclass_and_readable(rust_pg: object) -> None:
    """PostgreSQL resolves a TOAST table by its qualified name and prints
    its oid as that name; a superuser can read it (empty here, as nothing
    has been moved out of line)."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop table if exists rp_toast_named")
        c.execute("create table rp_toast_named (a int, b text)")
        try:
            row = c.execute(
                "select oid, reltoastrelid from pg_class where relname = 'rp_toast_named'"
            ).fetchone()
            assert row is not None
            oid, toast = row
            name = f"pg_toast.pg_toast_{oid}"
            got = c.execute(
                "select %s::oid::regclass::text, to_regclass(%s)::oid",
                (toast, name),
            ).fetchone()
            try:
                count: object = c.execute(f"select count(*) from {name}").fetchone()
            except psycopg.Error as e:
                count = (e.sqlstate, str(e).splitlines()[0])
        finally:
            c.execute("drop table if exists rp_toast_named")
    assert (got, count) == ((name, toast), (0,))


# What `alter table rk1 rename to rk2` leaves of the table's other
# relations and constraints, by name and oid: PostgreSQL 15.20 renames the
# table in place, so its indexes, its TOAST table and its constraints keep
# their oids, and a primary key named for the table keeps that name.
RENAME_SETUP = [
    "drop table if exists rp_rk_ref, rp_rk1, rp_rk2",
    "create table rp_rk1 (a int primary key, b int unique, c text)",
    "create table rp_rk_ref (x int references rp_rk1)",
]
RENAME_RELATIONS = """
    select relname::text, oid from pg_class
     where relname in ('rp_rk1_pkey', 'rp_rk1_b_key')
        or oid = (select reltoastrelid from pg_class where relname in ('rp_rk1', 'rp_rk2'))
     order by 1
"""
RENAME_CONSTRAINTS = """
    select conname::text, oid from pg_constraint
     where conname in ('rp_rk1_pkey', 'rp_rk1_b_key', 'rp_rk_ref_x_fkey') order by 1
"""


@pytest.mark.backlog_fixed("RP-1846")
def test_a_renamed_table_keeps_its_indexes_and_constraints(rust_pg: object) -> None:
    """RENAME TABLE re-minted the oids of the table's primary key, unique
    index and (since RP-1140) TOAST table, and renamed a primary key named
    for the table: `rp_rk1_pkey` became `rp_rk2_pkey`, and the unique
    constraint dropped out of `pg_class` and `pg_constraint` (RP-1846)."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for s in RENAME_SETUP:
            c.execute(s)
        try:
            before = (
                c.execute(RENAME_RELATIONS).fetchall(),
                c.execute(RENAME_CONSTRAINTS).fetchall(),
            )
            c.execute("alter table rp_rk1 rename to rp_rk2")
            after = (
                c.execute(RENAME_RELATIONS).fetchall(),
                c.execute(RENAME_CONSTRAINTS).fetchall(),
            )
        finally:
            c.execute("drop table if exists rp_rk_ref, rp_rk1, rp_rk2")
    assert before[0][0][0].startswith("pg_toast_")
    assert [n for n, _ in before[0][1:]] == ["rp_rk1_b_key", "rp_rk1_pkey"]
    assert [n for n, _ in before[1]] == ["rp_rk1_b_key", "rp_rk1_pkey", "rp_rk_ref_x_fkey"]
    assert after == before
