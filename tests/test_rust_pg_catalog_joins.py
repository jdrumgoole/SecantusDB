"""Joins of system catalogs, answered as PostgreSQL 15.20 answers them.

A join of `pg_attribute` (or `pg_type`) to a relation the query names reads
the catalog for the other side's key, as PostgreSQL's nested loop probes
`pg_attribute_relid_attnum_index` (RP-1768). These are the shapes that
reduction meets -- either side first, LEFT joins, a name two schemas hold,
no matching relation, several outer rows -- each run unprepared and then as
a prepared statement, the path a driver takes from its fifth execution.
The answers were recorded on a throwaway PostgreSQL 15.20 cluster
(2026-12-02) after the same setup.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from tests.test_rust_pgserver_slice import BINARY, _Server

pytestmark = pytest.mark.skipif(not BINARY.exists(), reason="secantusd-pg not built")

SETUP = [
    'CREATE TABLE cj_a (a int, b text COLLATE "C", c numeric(5,2), d varchar(9))',
    "CREATE TABLE cj_b (x int PRIMARY KEY)",
    "CREATE SCHEMA cj_s",
    "CREATE TABLE cj_s.cj_a (z bool)",
]

QUERIES = {
    "inner_by_name": (
        "SELECT a.attname FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c"
        " ON c.oid = a.attrelid WHERE c.relname = 'cj_b' AND a.attnum > 0"
    ),
    "inner_reversed": (
        "SELECT a.attname, a.attnum FROM pg_catalog.pg_class c JOIN "
        "pg_catalog.pg_attribute a ON a.attrelid = c.oid WHERE c.relname = 'cj_b' "
        "AND a.attnum > 0"
    ),
    "three_way_ordered": (
        "SELECT a.attname, coll.collname FROM pg_catalog.pg_attribute a JOIN "
        "pg_catalog.pg_class c ON c.oid = a.attrelid LEFT JOIN "
        "pg_catalog.pg_collation coll ON coll.oid = a.attcollation WHERE c.relname "
        "= 'cj_b' AND a.attnum > 0 ORDER BY a.attnum"
    ),
    "three_way_c": (
        "SELECT a.attname, coll.collname FROM pg_catalog.pg_attribute a JOIN "
        "pg_catalog.pg_class c ON c.oid = a.attrelid LEFT JOIN "
        "pg_catalog.pg_collation coll ON coll.oid = a.attcollation WHERE c.relname "
        "= 'cj_a' AND c.relnamespace = 'public'::regnamespace AND a.attnum > 0 "
        "ORDER BY a.attnum"
    ),
    "two_schemas": (
        "SELECT n.nspname, a.attname FROM pg_catalog.pg_attribute a JOIN "
        "pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n"
        " ON n.oid = c.relnamespace WHERE c.relname = 'cj_a' AND a.attnum > 0 ORDER"
        " BY 1, a.attnum"
    ),
    "no_such_relation": (
        "SELECT a.attname FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c"
        " ON c.oid = a.attrelid WHERE c.relname = 'cj_none' AND a.attnum > 0"
    ),
    "left_from_class": (
        "SELECT c.relname, a.attname FROM pg_catalog.pg_class c LEFT JOIN "
        "pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 WHERE "
        "c.relname IN ('cj_a', 'cj_b', 'cj_none') ORDER BY c.relnamespace, "
        "c.relname, a.attnum"
    ),
    "type_join": (
        "SELECT a.attname, t.typname FROM pg_catalog.pg_attribute a JOIN "
        "pg_catalog.pg_type t ON t.oid = a.atttypid WHERE a.attrelid = "
        "'public.cj_a'::regclass AND a.attnum > 0 ORDER BY a.attnum"
    ),
    "type_join_reversed": (
        "SELECT t.typname FROM pg_catalog.pg_type t JOIN pg_catalog.pg_attribute a "
        "ON a.atttypid = t.oid WHERE a.attrelid = 'public.cj_a'::regclass AND "
        "a.attnum = 3"
    ),
    "system_columns": (
        "SELECT a.attname FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c"
        " ON c.oid = a.attrelid WHERE c.relname = 'cj_b' ORDER BY a.attnum"
    ),
    "index_relation": (
        "SELECT a.attname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_attribute a"
        " ON a.attrelid = c.oid WHERE c.relname = 'cj_b_pkey'"
    ),
    "catalog_relation": (
        "SELECT a.attname FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c"
        " ON c.oid = a.attrelid WHERE c.relname = 'pg_am' AND a.attnum > 0 ORDER BY"
        " a.attnum"
    ),
}

WANT = {
    "inner_by_name": [("x",)],
    "inner_reversed": [("x", "1")],
    "three_way_ordered": [("x", "None")],
    "three_way_c": [("a", "None"), ("b", "C"), ("c", "None"), ("d", "default")],
    "two_schemas": [
        ("cj_s", "z"),
        ("public", "a"),
        ("public", "b"),
        ("public", "c"),
        ("public", "d"),
    ],
    "no_such_relation": [],
    "left_from_class": [
        ("cj_a", "a"),
        ("cj_a", "b"),
        ("cj_a", "c"),
        ("cj_a", "d"),
        ("cj_b", "x"),
        ("cj_a", "z"),
    ],
    "type_join": [("a", "int4"), ("b", "text"), ("c", "numeric"), ("d", "varchar")],
    "type_join_reversed": [("numeric",)],
    "system_columns": [
        ("tableoid",),
        ("cmax",),
        ("xmax",),
        ("cmin",),
        ("xmin",),
        ("ctid",),
        ("x",),
    ],
    "index_relation": [("x",)],
    "catalog_relation": [("oid",), ("amname",), ("amhandler",), ("amtype",)],
}


@pytest.mark.parametrize("name", sorted(QUERIES))
def test_a_catalog_join_answers_as_postgresql_does(tmp_path: Path, name: str) -> None:
    with _Server(tmp_path) as server, server.connect() as conn:
        for sql in SETUP:
            conn.execute(sql)
        for prepare in (False, True):
            got = [
                tuple(map(str, r)) for r in conn.execute(QUERIES[name], prepare=prepare).fetchall()
            ]
            assert got == WANT[name], (name, prepare)
