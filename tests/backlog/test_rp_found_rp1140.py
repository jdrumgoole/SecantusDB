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


@pytest.mark.backlog_fixed("RP-1845")
def test_a_toast_table_is_named_by_regclass_and_readable(rust_pg: object) -> None:
    """A TOAST table's oid printed bare, `to_regclass` of its qualified
    name was NULL and reading it was 42P01: PostgreSQL resolves it by that
    name and a superuser can read it (empty here, as nothing has been moved
    out of line) (RP-1845)."""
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


@pytest.mark.backlog_fixed("RP-1845")
def test_a_toast_table_is_found_only_in_its_schema(rust_pg: object) -> None:
    """A `pg_toast_<n>` no table has, or a TOAST table's bare name while
    `pg_toast` is off the path, is 42P01 by the name as written, as
    PostgreSQL 15.20 answers; with `pg_toast` on the path the bare name
    reads it."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop table if exists rp_toast_path")
        c.execute("create table rp_toast_path (b text)")
        try:
            (oid,) = c.execute(
                "select oid from pg_class where relname = 'rp_toast_path'"
            ).fetchone()  # type: ignore[misc]
            got = []
            for q in (
                "select count(*) from pg_toast.pg_toast_999999999",
                f"select count(*) from pg_toast_{oid}",
            ):
                try:
                    got.append(c.execute(q).fetchone())
                except psycopg.Error as e:
                    got.append((e.sqlstate, str(e).splitlines()[0]))
            c.execute("set search_path = pg_toast, public")
            got.append(c.execute(f"select count(*) from pg_toast_{oid}").fetchone())
        finally:
            c.execute("reset search_path")
            c.execute("drop table if exists rp_toast_path")
    assert got == [
        ("42P01", 'relation "pg_toast.pg_toast_999999999" does not exist'),
        ("42P01", f'relation "pg_toast_{oid}" does not exist'),
        (0,),
    ]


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
