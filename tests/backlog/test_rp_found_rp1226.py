"""Gap tests of the divergences found while working RP-1226 (an `ARRAY[...]`
of one domain was typed by its base in `pg_get_viewdef`; fixed): a
multi-dimensional `ARRAY[ARRAY[...]]` printed its sub-arrays cast to the
element type, and a cast of an `ARRAY[...]` to an array type printed as a
cast of the whole array, an empty one parenthesised (both fixed); a view
over a subscripted `ARRAY[...]` could not be created, and a view column
over an array of a domain had no `pg_attribute` row (both fixed).

The expected answers were measured on PostgreSQL 15.20 (port 5415, in a
scratch database) on 2026-11-29.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_SETUP = [
    "drop table if exists u1226 cascade",
    "drop domain if exists dint1226",
    "create domain dint1226 as int",
    "create table u1226 (k int, dd dint1226)",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute(_SETUP[0])
        c.execute(_SETUP[1])


def _viewdefs(dsn: str, query: str) -> tuple[str, str]:
    """`pg_get_viewdef` of a view over `query`, plain and pretty."""
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
        c.execute(f"create view v1226 as {query}")
        row = c.execute(
            "select pg_get_viewdef('v1226'::regclass), pg_get_viewdef('v1226'::regclass, true)"
        ).fetchone()
        c.execute(_SETUP[0])
    assert row is not None
    return row


# A multi-dimensional array is of its sub-arrays' type (`multidims`); the
# printer typed it as an array of an array and cast each sub-array to the
# element type: `ARRAY[(ARRAY[u1226.k])::integer, ...]`.
@pytest.mark.backlog_fixed("RP-1350")
def test_pg_get_viewdef_of_a_multidimensional_array(dsn: str) -> None:
    got = _viewdefs(dsn, "select array[array[k], array[k]] as x from u1226")
    assert got == (
        " SELECT ARRAY[ARRAY[u1226.k], ARRAY[u1226.k]] AS x\n   FROM u1226;",
        " SELECT ARRAY[ARRAY[u1226.k], ARRAY[u1226.k]] AS x\n   FROM u1226;",
    )


# `transformTypeCast` hands the target's element type to the members of an
# `ARRAY[...]` cast to an array type; the printer printed a cast of the
# whole array, `(ARRAY[u1226.k, u1226.k])::bigint[]`, and an empty one as
# `(ARRAY[])::integer[]`.
@pytest.mark.backlog_fixed("RP-1351")
def test_pg_get_viewdef_of_an_array_cast_to_an_array_type(dsn: str) -> None:
    got = [
        _viewdefs(dsn, q)
        for q in (
            "select array[k, k]::bigint[] as x from u1226",
            "select array[array[k], array[k]]::bigint[] as x from u1226",
            "select array[]::int[] as x from u1226",
        )
    ]
    assert got == [
        (
            " SELECT ARRAY[(u1226.k)::bigint, (u1226.k)::bigint] AS x\n   FROM u1226;",
            " SELECT ARRAY[u1226.k::bigint, u1226.k::bigint] AS x\n   FROM u1226;",
        ),
        (
            " SELECT ARRAY[ARRAY[(u1226.k)::bigint], ARRAY[(u1226.k)::bigint]] AS x\n"
            "   FROM u1226;",
            " SELECT ARRAY[ARRAY[u1226.k::bigint], ARRAY[u1226.k::bigint]] AS x\n   FROM u1226;",
        ),
        (
            " SELECT ARRAY[]::integer[] AS x\n   FROM u1226;",
            " SELECT ARRAY[]::integer[] AS x\n   FROM u1226;",
        ),
    ]


# `select (array[1, 2])[1]` ran, but a view over it was 42601 `syntax error
# at or near "["`: the deparsed text had lost the parentheses. PostgreSQL
# 15.20 creates it and reads 1 back.
@pytest.mark.backlog_fixed("RP-1352")
def test_view_over_a_subscripted_array_expression(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop view if exists s1226")
        try:
            c.execute("create view s1226 as select (array[1, 2])[1] as x")
            got: object = c.execute("select * from s1226").fetchall()
        except psycopg.Error as e:
            got = (e.sqlstate, str(e).splitlines()[0])
        c.execute("drop view if exists s1226")
    assert got == [(1,)]


# A view column over an array of a domain is `dint1226[]` in pg_attribute
# on PostgreSQL 15.20; the view had no pg_attribute row at all.
@pytest.mark.backlog_fixed("RP-1353")
def test_view_column_over_an_array_of_a_domain(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
        c.execute("create view a1226 as select array[dd, dd] as x from u1226")
        got = c.execute(
            "select attname, format_type(atttypid, atttypmod) from pg_attribute"
            " where attrelid = 'a1226'::regclass and attnum > 0"
        ).fetchall()
        c.execute(_SETUP[0])
    assert got == [("x", "dint1226[]")]
