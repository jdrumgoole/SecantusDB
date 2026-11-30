"""`btree_gin`'s opclasses (RP-287): each type's GIN pages, and the pages a
SERIALIZABLE scan of an array of it locks.

Every expected value was measured on a fresh private PostgreSQL 15.20
cluster with the same statements.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.conftest import pg_answer

#: Each type: its declaration, and the value of row `{g}`.
TYPES = {
    "bytea": (
        "bytea",
        "substring(decode(md5({g}::text) || md5({g}::text), 'hex') from 1 for 4 + {g} % 28)",
    ),
    "bytea_long": ("bytea", "decode(repeat(md5({g}::text), 1 + {g} % 12), 'hex')"),
    "bpchar": ("char(20)", "substr(md5({g}::text), 1, 3 + {g} % 9)"),
    "name": ("name", "substr(md5({g}::text), 1, 3 + {g} % 9)"),
    "char": ('"char"', "chr(1 + ({g} * 7) % 120)"),
    "bit": ("bit(40)", "({g}::bigint * 104729)::bit(40)"),
    "varbit": (
        "varbit",
        "substring(({g}::bigint * 7919)::bit(40)::text from 35 - {g} % 30)::varbit",
    ),
    "money": ("money", "(((({g}::bigint * 7919) % 200117) - 90000)::numeric / 100)::money"),
    "uuid": ("uuid", "md5({g}::text)::uuid"),
    "inet": (
        "inet",
        "(case when {g} % 3 = 0 then '10.' || ({g} * 7) % 256 || '.' || ({g} * 13) % 251"
        " || '.' || {g} % 256 || '/' || 8 + {g} % 25 else '2001:db8:'"
        " || to_hex(({g} * 7919) % 65536) || '::' || to_hex({g} % 65536) end)::inet",
    ),
    "cidr": (
        "cidr",
        "network(('10.' || ({g} * 7) % 256 || '.' || ({g} * 13) % 251 || '.' || {g} % 256"
        " || '/' || 16 + {g} % 17)::inet)",
    ),
    "macaddr": ("macaddr", "substr(md5({g}::text), 1, 12)::macaddr"),
    "macaddr8": ("macaddr8", "substr(md5({g}::text), 1, 16)::macaddr8"),
}

#: The pages of the index filled row by row, the one built over the rows,
#: the multi-column one, and the one over an array of the type.
PAGES: dict[str, tuple[int, int, int, int]] = {
    "bytea": (33, 42, 47, 26),
    "bytea_long": (98, 131, 134, 70),
    "bpchar": (34, 44, 46, 27),
    "name": (63, 81, 92, 46),
    "char": (4, 4, 6, 4),
    "bit": (37, 37, 39, 23),
    "varbit": (23, 31, 37, 20),
    "money": (18, 29, 39, 19),
    "uuid": (31, 37, 46, 23),
    "inet": (34, 39, 44, 24),
    "cidr": (18, 29, 39, 19),
    "macaddr": (18, 29, 39, 19),
    "macaddr8": (18, 29, 39, 19),
}

#: What inserting the array of row 5, 1233, 1234, 1235, 1300 and 700 does to
#: a transaction that scanned for row 1234's element.
CONFLICTS: dict[str, str] = {
    "bytea": "ok ok 40001 ok ok ok",
    "bytea_long": "ok ok 40001 ok ok ok",
    "bpchar": "ok ok 40001 ok ok ok",
    "name": "ok ok 40001 ok ok ok",
    "char": "ok 40001 40001 ok 40001 40001",
    "bit": "ok 40001 40001 40001 ok ok",
    "varbit": "ok ok 40001 ok ok ok",
    "money": "ok ok 40001 ok ok ok",
    "uuid": "ok ok 40001 ok ok ok",
    "inet": "ok ok 40001 ok ok ok",
    "cidr": "ok 40001 40001 ok ok ok",
    "macaddr": "ok ok 40001 ok ok ok",
    "macaddr8": "ok ok 40001 ok ok ok",
}

#: The pages of an index whose build passes `maintenance_work_mem` (1 MB).
SPILLED: dict[str, tuple[str, str, int]] = {
    "interval": ("interval", "make_interval(secs => (g::bigint * 7919) % 2000003)", 232),
    "timetz": (
        "timetz",
        "(make_time(g % 24, g % 60, (g % 61)::float8)::text || '+' || (g % 13))::timetz",
        232,
    ),
    "macaddr8": ("macaddr8", "substr(md5(g::text), 1, 16)::macaddr8", 163),
    # By value, so not counted.
    "money": ("money", "((g::bigint * 7919) % 20011)::numeric::money", 114),
}


def _value(name: str, g: str) -> str:
    return TYPES[name][1].replace("{g}", g)


def _pages(conn: Any, name: str) -> tuple:
    typ = TYPES[name][0]
    conn.execute("begin")
    try:
        for s in (
            "create extension if not exists btree_gin",
            f"create table rp287_s (a {typ}, b int4)",
            "create index rp287_i on rp287_s using gin (a) with (fastupdate = off)",
            f"insert into rp287_s select {_value(name, 'g')}, g % 100"
            " from generate_series(1, 4000) g",
            "create index rp287_b on rp287_s using gin (a)",
            "create index rp287_m on rp287_s using gin (a, b)",
            f"create table rp287_a (a {typ}[])",
            f"insert into rp287_a select array[{_value(name, 'g')}, {_value(name, '(g + 7)')}]"
            f"::{typ}[] from generate_series(1, 2000) g",
            "create index rp287_ai on rp287_a using gin (a)",
        ):
            got = pg_answer(conn, s)
            if got[0] == "err":
                return got
        got = pg_answer(
            conn,
            "select "
            + ", ".join(
                f"(pg_relation_size('{i}') / 8192)::int"
                for i in ("rp287_i", "rp287_b", "rp287_m", "rp287_ai")
            ),
        )
        return got[1][0] if got[0] == "ok" else got
    finally:
        conn.execute("rollback")


def _conflicts(a: Any, b: Any, name: str, measure: str | None = None) -> str:
    """Session `a` scans for row 1234's element and `b` inserts another
    row: the two fail to serialize exactly when that row's key falls on a
    page the scan locked. `measure` (an ANALYZE or a VACUUM of `rp287_c`)
    runs before the fourth round, as autovacuum's may at any moment."""
    typ = TYPES[name][0]
    out = []
    try:
        for s in (
            f"create table rp287_c (a {typ}[])",
            "create table rp287_o (n int)",
            "create index rp287_ci on rp287_c using gin (a) with (fastupdate = off)",
            f"insert into rp287_c select array[{_value(name, 'g')}]::{typ}[]"
            " from generate_series(1, 3000) g",
        ):
            a.execute(s)

        def literal(g: int) -> str:
            row = a.execute(f"select array[{_value(name, str(g))}]::{typ}[]::text").fetchone()
            return row[0].replace("'", "''")

        scanned = literal(1234)
        for g in (5, 1233, 1234, 1235, 1300, 700):
            if measure is not None and g == 1235:
                a.execute(measure)
            inserted = literal(g)
            for s in (a, b):
                s.execute("begin isolation level serializable")
                s.execute("set local enable_seqscan = off")
            a.execute(f"select * from rp287_c where a @> '{scanned}'::{typ}[]")
            b.execute("select * from rp287_o")
            outcome = "ok"
            try:
                b.execute(f"insert into rp287_c values ('{inserted}')")
                b.execute("commit")
                a.execute("insert into rp287_o values (1)")
                a.execute("commit")
            except psycopg.Error as e:
                outcome = str(e.sqlstate)
            finally:
                a.execute("rollback")
                b.execute("rollback")
            out.append(outcome)
        return " ".join(out)
    finally:
        a.execute("drop table if exists rp287_c, rp287_o")


def _spilled(conn: Any, typ: str, value: str) -> tuple:
    conn.execute("begin")
    try:
        for s in (
            "create extension if not exists btree_gin",
            "set local maintenance_work_mem = '1MB'",
            f"create table rp287_w (a {typ})",
            f"insert into rp287_w select {value} from generate_series(1, 30000) g",
            "create index rp287_wi on rp287_w using gin (a)",
        ):
            got = pg_answer(conn, s)
            if got[0] == "err":
                return got
        return pg_answer(conn, "select pg_relation_size('rp287_wi') / 8192")
    finally:
        conn.execute("rollback")


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("name", sorted(TYPES))
def test_a_btree_gin_index_over_each_type_has_its_pages(pg: Any, name: str) -> None:
    """Only the number, date and `text` types (and `timetz`) were modelled:
    `pg_relation_size` read 0 for a GIN index over any of these, or over an
    array of one. The index filled row by row splits where its type's
    comparison puts each key, so its size checks the order too."""
    assert _pages(pg, name) == PAGES[name]


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("name", sorted(CONFLICTS))
def test_a_scan_of_an_array_of_each_type_locks_its_gin_pages(rust_pg: Any, name: str) -> None:
    """A SERIALIZABLE `@>` over an array of any of these locked the whole
    index, so every insert failed to serialize (40001). PostgreSQL locks
    the pages its keys are on, so one falling elsewhere commits."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        assert _conflicts(a, b, name) == CONFLICTS[name]


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("name", sorted(SPILLED))
def test_a_gin_build_counts_its_by_reference_keys(pg: Any, name: str) -> None:
    """`getDatumCopy` adds a by-reference key to the memory a build may use,
    a fixed-length one too. An `interval`'s and a `timetz`'s were not
    counted, so a build passing `maintenance_work_mem` dumped its keys too
    seldom (146 and 157 pages here, PostgreSQL's 232 for both)."""
    typ, value, pages = SPILLED[name]
    assert _spilled(pg, typ, value) == ("ok", [(pages,)])


@pytest.mark.backlog("RP-287")
def test_a_btree_gin_enum_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over an enum is not modelled (4-byte label OIDs
    ordered by `gin_enum_cmp`): here `pg_relation_size` reads 0."""
    conn = pg
    conn.execute("begin")
    try:
        for s in (
            "create extension if not exists btree_gin",
            "create type rp287_mood as enum ('zeta', 'alpha', 'mid', 'omega', 'beta')",
            "create table rp287_e (a rp287_mood)",
            "insert into rp287_e select (array['zeta', 'alpha', 'mid', 'omega', 'beta'])"
            "[1 + g % 5]::rp287_mood from generate_series(1, 20000) g",
            "create index rp287_ei on rp287_e using gin (a)",
        ):
            got = pg_answer(conn, s)
            assert got[0] == "ok", got
        got = pg_answer(conn, "select pg_relation_size('rp287_ei') / 8192")
    finally:
        conn.execute("rollback")
    assert got == ("ok", [(7,)])
