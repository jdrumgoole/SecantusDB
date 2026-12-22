"""RP-798: `pg_get_viewdef` of a system view prints its rule's analysed
query, as PostgreSQL's `get_query_def` does; and the gap tests of the
divergences found while working it.

The expected answers were measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster (locale C.UTF-8), whose `template1` the 140
system views come from. A digest is the md5 of the rows' `repr`, sorted.
"""

from __future__ import annotations

import hashlib
from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture()
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        yield c


def _answer(c: psycopg.Connection, sql: str) -> Any:
    try:
        cur = c.execute(sql)
        return cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        return f"{e.sqlstate} {e.diag.message_primary}"


_EVERY_VIEW = (
    "select n.nspname, c.relname, pg_get_viewdef(c.oid{form}) from pg_class c"
    " join pg_namespace n on n.oid = c.relnamespace"
    " where c.relkind = 'v' and c.oid < 16384"
)

# By search path, then by the function's second argument: plain, pretty,
# and wrapped at column 80. `information_schema` on the path leaves its
# relations, types and functions unqualified.
_DIGESTS = {
    "public": {
        "": "e728864d50cac1a5625a9a8257214aeb",
        ", true": "7dfab5b03109d9aec7631dfc97ea4359",
        ", 80": "e4fa817bf4bf5c3df8b1c98531f6a710",
    },
    "information_schema": {
        "": "960eb8a734f4b40bac1a6ddb92742ae7",
        ", true": "12af4dbea5de7c0e8f93ffefdabffcc1",
        ", 80": "ea17b54e960c76274ef254fdbd16d55d",
    },
}


@pytest.mark.backlog_fixed("RP-798")
@pytest.mark.parametrize("path", list(_DIGESTS))
def test_every_system_views_definition(path: str, conn: psycopg.Connection) -> None:
    conn.execute(f"set search_path to {path}")
    got = {}
    for form in _DIGESTS[path]:
        rows = _answer(conn, _EVERY_VIEW.format(form=form))
        assert len(rows) == 140, rows
        assert [r[:2] for r in rows if r[2] is None] == []
        got[form] = hashlib.md5(repr(sorted(rows)).encode()).hexdigest()
    assert got == _DIGESTS[path]


# The executor answers the function, wherever the call stands: a select
# list is evaluated as its rows are sent, after the statement has run, and
# a definition was NULL there while the function was not known as one the
# executor answers.
@pytest.mark.backlog_fixed("RP-798")
@pytest.mark.parametrize(
    "query",
    [
        "select pg_get_viewdef(oid) from pg_class where relname = 'pg_stats_ext'",
        "select pg_get_viewdef(oid) from pg_class where relname = 'pg_stats_ext' order by oid",
        "select pg_get_viewdef(c.oid) from pg_class c join pg_namespace n"
        " on n.oid = c.relnamespace where c.relname = 'pg_stats_ext'",
        "select case when true then pg_get_viewdef(c.oid) end from pg_class c"
        " left join pg_namespace n on n.oid = c.relnamespace where c.relname = 'pg_stats_ext'",
        "select d from pg_class c, lateral (select pg_get_viewdef(c.oid) as d) s"
        " where c.relname = 'pg_stats_ext'",
        "select max(pg_get_viewdef(oid)) from pg_class where relname = 'pg_stats_ext'",
        "select (select pg_get_viewdef('pg_stats_ext'::regclass))",
        "select pg_get_viewdef('pg_stats_ext')",
        "select pg_get_viewdef('pg_catalog.pg_stats_ext', false)",
    ],
)
def test_the_definition_wherever_the_call_stands(query: str, conn: psycopg.Connection) -> None:
    rows = _answer(conn, query)
    assert [hashlib.md5(str(r[0]).encode()).hexdigest() for r in rows] == [_STATS_EXT_MD5]


# `select md5(pg_get_viewdef('pg_stats_ext'::regclass))`.
_STATS_EXT_MD5 = "1abe81d0563a33fe90fcdebadfa23608"


# What is qualified is what the session's path does not find, a temporary
# table being found before `pg_catalog`.
@pytest.mark.backlog_fixed("RP-798")
def test_a_relation_a_temporary_table_hides_is_qualified(conn: psycopg.Connection) -> None:
    ask = "select substring(pg_get_viewdef('pg_catalog.pg_views'::regclass) from 'JOIN.*ON')"
    before = _answer(conn, ask)
    conn.execute("create temp table pg_namespace (x int)")
    assert [before, _answer(conn, ask)] == [
        [("JOIN pg_namespace n ON",)],
        [("JOIN pg_catalog.pg_namespace n ON",)],
    ]


# The `text` form names a relation as a regclass does. A name that is none
# was NULL here, and a qualified or quoted one found nothing.
@pytest.mark.backlog_fixed("RP-798")
def test_a_view_given_by_name(conn: psycopg.Connection) -> None:
    conn.execute("drop schema if exists s798 cascade")
    conn.execute("create schema s798")
    conn.execute('create view s798."V x" as select 1 as one')
    got = [
        _answer(conn, q)
        for q in [
            "select pg_get_viewdef('s798.\"V x\"')",
            "select pg_get_viewdef('pg_class')",
            "select pg_get_viewdef('tables')",
            "select pg_get_viewdef('nosch798.x')",
            "select pg_get_viewdef('pg_views'::regclass, null::bool)",
        ]
    ]
    conn.execute("drop schema s798 cascade")
    assert got == [
        [(" SELECT 1 AS one;",)],
        [(None,)],
        '42P01 relation "tables" does not exist',
        '3F000 schema "nosch798" does not exist',
        [(None,)],
    ]


# `format_type` names a type by its oid, so `"char"` is not `character`:
# the analysis' messages printed the latter.
@pytest.mark.backlog_fixed("RP-1713")
def test_a_char_is_named_in_a_views_type_error(conn: psycopg.Connection) -> None:
    got = [
        _answer(conn, "create view v798c as values ('a'::\"char\"), (1)"),
        _answer(conn, "create view v798c as select 'a'::\"char\" as x union select 1"),
    ]
    assert got == [
        '42804 VALUES types "char" and integer cannot be matched',
        '42804 UNION types "char" and integer cannot be matched',
    ]


# `MatchText`'s `%` and `_` match a newline as any other character, and a
# pattern spans the whole text.
@pytest.mark.backlog_fixed("RP-1709")
def test_like_matches_across_a_newline(conn: psycopg.Connection) -> None:
    conn.execute("drop table if exists t1709")
    conn.execute("create table t1709 (id int primary key, t text)")
    conn.execute("insert into t1709 values (1, E'a\\nb'), (2, 'a b'), (3, E'a b\\n')")
    got = {
        w: _answer(conn, f"select id from t1709 where {w} order by id")
        for w in ["t like '%b'", "t like 'a_b'", "t ilike 'A%B'", "t not like '%b'"]
    }
    conn.execute("drop table t1709")
    got["constant"] = _answer(conn, "select E'a\\nb' like '%b%', E'a\\nb' not like 'a_b'")
    assert got == {
        "t like '%b'": [(1,), (2,)],
        "t like 'a_b'": [(1,), (2,)],
        "t ilike 'A%B'": [(1,), (2,)],
        "t not like '%b'": [(3,)],
        "constant": [(True, False)],
    }


@pytest.mark.backlog_fixed("RP-1710")
def test_pg_views_lists_the_system_views(conn: psycopg.Connection) -> None:
    got = _answer(
        conn,
        "select count(*), count(definition) from pg_views"
        " where schemaname in ('pg_catalog', 'information_schema')",
    )
    assert got == [(140, 140)]


@pytest.mark.backlog_fixed("RP-1711")
def test_viewdef_of_a_series_to_a_smallint_column(conn: psycopg.Connection) -> None:
    conn.execute(
        "create or replace view v1711 as select c.relname, g.n"
        " from pg_class c, generate_series(1, c.relnatts) g(n)"
    )
    got = _answer(conn, "select pg_get_viewdef('v1711'::regclass)")
    conn.execute("drop view v1711")
    assert got == [
        (
            " SELECT c.relname,\n    g.n\n   FROM pg_class c,\n"
            "    LATERAL generate_series(1, (c.relnatts)::integer) g(n);",
        )
    ]


@pytest.mark.backlog_fixed("RP-1712")
def test_a_lateral_pg_stat_get_replication_slot(conn: psycopg.Connection) -> None:
    got = _answer(
        conn,
        "select s.slot_name, s.spill_txns from pg_replication_slots r,"
        " lateral pg_stat_get_replication_slot(slot_name) s",
    )
    assert got == []


@pytest.mark.backlog_fixed("RP-1712")
def test_pg_stat_get_replication_slot_of_an_unknown_slot(conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 answers a slot with no statistics with its name,
    every counter zero and ``stats_reset`` NULL, one row."""
    got = _answer(conn, "select * from pg_stat_get_replication_slot('x')")
    assert got == [("x", 0, 0, 0, 0, 0, 0, 0, 0, None)]
