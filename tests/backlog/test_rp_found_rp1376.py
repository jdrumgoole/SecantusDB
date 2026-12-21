"""RP-1376: ALTER TABLE / VIEW / SEQUENCE / MATERIALIZED VIEW / FOREIGN
TABLE ... SET SCHEMA, and the divergences found while working it.

Fixed with it: a table's rename (and its move) leaving behind the foreign
keys that reference it, its triggers, rules, statistics objects,
inheritance children and the sequences it owns (RP-1850). Open: an unnamed
UNIQUE constraint's index named with its table's schema (RP-1851), a
PL/pgSQL assignment written with `=` (RP-1852) and a move into
`pg_catalog` (RP-1853).

An answer is the rows for a query, the command tag for a statement that
returns none, or `(sqlstate, message, detail, hint)` for an error. The
expected answers were measured on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DROP = [
    "drop table if exists tt1376",
    "drop schema if exists s1376 cascade",
    "drop schema if exists o1376 cascade",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for q in _DROP:
            c.execute(q)


def _answer(c: psycopg.Connection[Any], q: str) -> Any:
    try:
        cur = c.execute(q)
        return cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        d = e.diag
        return (e.sqlstate, d.message_primary, d.message_detail, d.message_hint)


def answers(dsn: str, statements: list[str]) -> list[Any]:
    """Each statement's answer, after `_DROP` and the two schemas made."""
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, "create schema s1376", "create schema o1376"]:
            c.execute(q)
        return [_answer(c, q) for q in statements]


_RELATIONS = (
    "select relname::text, relnamespace::regnamespace::text from pg_class"
    " where relnamespace in ('s1376'::regnamespace, 'o1376'::regnamespace)"
    " order by 1"
)


@pytest.mark.backlog_fixed("RP-1376")
def test_set_schema_checks_as_alter_table_namespace(dsn: str) -> None:
    """SET SCHEMA matched the statement's kind to the relation's, refused an
    owned sequence and an index, found both schemas, refused a temporary
    relation, and refused a name the relation's index or owned sequence
    holds in the target schema -- all as `AlterTableNamespace` does."""
    got = answers(
        dsn,
        [
            "create table s1376.t (id serial primary key, a int)",
            "create index ti on s1376.t (a)",
            "create view s1376.v as select a from s1376.t",
            "create type s1376.ct as (a int)",
            "alter view s1376.t set schema o1376",
            "alter sequence s1376.v set schema o1376",
            "alter materialized view s1376.t set schema o1376",
            "alter foreign table s1376.t set schema o1376",
            "alter table s1376.ct set schema o1376",
            "alter table s1376.ti set schema o1376",
            "alter sequence s1376.t_id_seq set schema o1376",
            "alter view if exists s1376.nosuch set schema o1376",
            "alter table s1376.nosuch set schema o1376",
            "alter table nosch1376.t set schema o1376",
            "alter table s1376.t set schema nosch1376",
            "create temp table tt1376 (a int)",
            "alter table tt1376 set schema o1376",
            "create table o1376.ti (a int)",
            "alter table s1376.t set schema o1376",
            "drop table o1376.ti",
            "create table o1376.t_id_seq (a int)",
            "alter table s1376.t set schema o1376",
            "drop table o1376.t_id_seq",
            "alter table s1376.t set schema s1376",
        ],
    )
    assert got[4:] == [
        ("42809", '"t" is not a view', None, None),
        ("42809", '"v" is not a sequence', None, None),
        ("42809", '"t" is not a materialized view', None, None),
        ("42809", '"t" is not a foreign table', None, None),
        ("42809", '"ct" is a composite type', None, "Use ALTER TYPE instead."),
        (
            "42809",
            'cannot change schema of index "ti"',
            None,
            "Change the schema of the table instead.",
        ),
        (
            "0A000",
            "cannot move an owned sequence into another schema",
            'Sequence "t_id_seq" is linked to table "t".',
            None,
        ),
        "ALTER VIEW",
        ("42P01", 'relation "s1376.nosuch" does not exist', None, None),
        ("3F000", 'schema "nosch1376" does not exist', None, None),
        ("3F000", 'schema "nosch1376" does not exist', None, None),
        "CREATE TABLE",
        ("0A000", "cannot move objects into or out of temporary schemas", None, None),
        "CREATE TABLE",
        ("42P07", 'relation "ti" already exists in schema "o1376"', None, None),
        "DROP TABLE",
        "CREATE TABLE",
        ("42P07", 'relation "t_id_seq" already exists in schema "o1376"', None, None),
        "DROP TABLE",
        "ALTER TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1376")
def test_set_schema_moves_a_relation_and_what_it_owns(dsn: str) -> None:
    """A table moved with its indexes and owned sequence, a view reading it
    followed it, and a view and a sequence moved by their own statements
    and by ALTER TABLE."""
    got = answers(
        dsn,
        [
            "create table s1376.t (id serial primary key, a int)",
            "create index ti on s1376.t (a)",
            "create view s1376.v as select a from s1376.t",
            "create sequence s1376.sq",
            "alter table s1376.t set schema o1376",
            "insert into o1376.t (a) values (5) returning id",
            "select pg_get_serial_sequence('o1376.t', 'id')",
            _RELATIONS,
            "select pg_get_viewdef('s1376.v'::regclass)",
            "alter view s1376.v set schema o1376",
            "alter sequence s1376.sq set schema o1376",
            "select nextval('o1376.sq')",
            "alter table o1376.v set schema s1376",
            _RELATIONS,
        ],
    )
    assert got[4:] == [
        "ALTER TABLE",
        [(1,)],
        [("o1376.t_id_seq",)],
        [
            ("sq", "s1376"),
            ("t", "o1376"),
            ("t_id_seq", "o1376"),
            ("t_pkey", "o1376"),
            ("ti", "o1376"),
            ("v", "s1376"),
        ],
        [(" SELECT t.a\n   FROM o1376.t;",)],
        "ALTER VIEW",
        "ALTER SEQUENCE",
        [(1,)],
        "ALTER TABLE",
        [
            ("sq", "o1376"),
            ("t", "o1376"),
            ("t_id_seq", "o1376"),
            ("t_pkey", "o1376"),
            ("ti", "o1376"),
            ("v", "s1376"),
        ],
    ]


@pytest.mark.backlog_fixed("RP-1850")
def test_rename_carries_what_hangs_off_the_table(dsn: str) -> None:
    """A table renamed, then moved, kept the foreign keys that reference it
    (its own included), its triggers, rules, statistics objects,
    inheritance children and owned sequence, which PostgreSQL keeps by its
    oid."""
    got = answers(
        dsn,
        [
            "create table s1376.t (id serial primary key, a int, b int)",
            "create table s1376.c (id int references s1376.t(id))",
            "create table s1376.self (id int primary key, up int references s1376.self(id))",
            "create table s1376.kid (k int) inherits (s1376.t)",
            "create function s1376.tf() returns trigger language plpgsql"
            " as 'begin new.a := 42; return new; end'",
            "create trigger trg before insert on s1376.t for each row execute function s1376.tf()",
            "create rule r as on update to s1376.t do also notify x1376",
            "create statistics s1376.st on a, b from s1376.t",
            "alter table s1376.t rename to t2",
            "insert into s1376.c values (99)",
            "insert into s1376.t2 (b) values (1) returning id, a",
            "select tgrelid::regclass::text from pg_trigger where tgname = 'trg'"
            " and tgrelid::regclass::text like '%1376%'",
            "select tablename::text, rulename::text from pg_rules where schemaname = 's1376'",
            "select stxrelid::regclass::text from pg_statistic_ext where stxname = 'st'",
            "select inhparent::regclass::text from pg_inherits"
            " where inhrelid = 's1376.kid'::regclass",
            "select pg_get_serial_sequence('s1376.t2', 'id')",
            "alter table s1376.t2 set schema o1376",
            "insert into s1376.c values (1)",
            "insert into s1376.c values (99)",
            "insert into o1376.t2 (b) values (2) returning id, a",
            "select tgrelid::regclass::text from pg_trigger where tgname = 'trg'"
            " and tgrelid::regclass::text like '%1376%'",
            "select schemaname::text, tablename::text from pg_rules where rulename = 'r'"
            " and schemaname like '%1376'",
            "select stxrelid::regclass::text from pg_statistic_ext where stxname = 'st'",
            "select inhparent::regclass::text from pg_inherits"
            " where inhrelid = 's1376.kid'::regclass",
            "select pg_get_serial_sequence('o1376.t2', 'id')",
            "alter table s1376.self rename to self2",
            "insert into s1376.self2 values (1, null), (2, 1)",
            "insert into s1376.self2 values (3, 9)",
            "drop table o1376.t2 cascade",
            "select count(*) from pg_class where relname = 't_id_seq'"
            " and relnamespace in ('s1376'::regnamespace, 'o1376'::regnamespace)",
        ],
    )
    missing = (
        "23503",
        'insert or update on table "c" violates foreign key constraint "c_id_fkey"',
        'Key (id)=(99) is not present in table "t2".',
        None,
    )
    assert got[8:] == [
        "ALTER TABLE",
        missing,
        [(1, 42)],
        [("s1376.t2",)],
        [("t2", "r")],
        [("s1376.t2",)],
        [("s1376.t2",)],
        [("s1376.t_id_seq",)],
        "ALTER TABLE",
        "INSERT 0 1",
        missing,
        [(2, 42)],
        [("o1376.t2",)],
        [("o1376", "t2")],
        [("o1376.t2",)],
        [("o1376.t2",)],
        [("o1376.t_id_seq",)],
        "ALTER TABLE",
        "INSERT 0 2",
        (
            "23503",
            'insert or update on table "self2" violates foreign key constraint "self_up_fkey"',
            'Key (up)=(9) is not present in table "self2".',
            None,
        ),
        "DROP TABLE",
        [(0,)],
    ]


@pytest.mark.backlog_fixed("RP-1851")
def test_unique_index_named_without_schema(dsn: str) -> None:
    """An unnamed UNIQUE constraint's index was named with its table's schema.

    Column-level, table-level and ALTER TABLE ADD UNIQUE all name it for
    the bare relation, as PostgreSQL 15.20 does.
    """
    got = answers(
        dsn,
        [
            "create table s1376.u (a int unique, b int, c int, unique (b, c))",
            "alter table s1376.u add unique (c)",
            "select relname::text from pg_class"
            " where relnamespace = 's1376'::regnamespace and relkind = 'i'"
            " order by 1",
        ],
    )
    assert got[2] == [("u_a_key",), ("u_b_c_key",), ("u_c_key",)]


@pytest.mark.backlog_fixed("RP-1852")
def test_plpgsql_assignment_with_equals(dsn: str) -> None:
    """`=` was taken as PL/pgSQL's assignment operator, as `:=` is."""
    got = answers(
        dsn,
        [
            "create function s1376.f1() returns int language plpgsql"
            " as 'declare x int := 1; begin x = 5; return x; end'",
            "select s1376.f1()",
            "create table s1376.tr (a int, b int)",
            "create function s1376.tg() returns trigger language plpgsql"
            " as 'begin new.a = 42; return new; end'",
            "create trigger tg before insert on s1376.tr for each row execute function s1376.tg()",
            "insert into s1376.tr (b) values (1) returning a",
        ],
    )
    assert [got[1], got[5]] == [[(5,)], [(42,)]]


@pytest.mark.backlog_fixed("RP-1853")
def test_set_schema_into_pg_catalog(dsn: str) -> None:
    """A superuser moved a relation into `pg_catalog`."""
    got = answers(
        dsn,
        [
            "create table s1376.m1376 (a int)",
            "alter table s1376.m1376 set schema pg_catalog",
            "select relnamespace::regnamespace::text from pg_class where relname = 'm1376'",
            "drop table if exists pg_catalog.m1376",
        ],
    )
    assert got[1:3] == ["ALTER TABLE", [("pg_catalog",)]]


@pytest.mark.backlog_fixed("RP-1853")
def test_relation_in_pg_catalog_is_found_by_name(dsn: str) -> None:
    """A relation moved into `pg_catalog` is found bare (the path reaches
    `pg_catalog` first) and qualified, moves on, and drops; TOAST refuses
    with `CheckSetNamespace`'s message (PostgreSQL 15.20)."""
    got = answers(
        dsn,
        [
            "create table s1376.t1853 (a int primary key)",
            "alter table s1376.t1853 set schema pg_catalog",
            "select relname::text, relnamespace::regnamespace::text from pg_class"
            " where relname in ('t1853', 't1853_pkey') order by 1",
            "insert into t1853 values (1)",
            "insert into pg_catalog.t1853 values (2)",
            "update t1853 set a = a",
            "select a from t1853 order by a",
            "select typnamespace::regnamespace::text from pg_type where typname = 't1853'",
            "alter table pg_catalog.t1853 set schema pg_toast",
            "alter table t1853 set schema information_schema",
            "select a from information_schema.t1853 order by a",
            "drop table information_schema.t1853",
            "create table s1376.u1853 (a int)",
            "alter table s1376.u1853 set schema pg_catalog",
            "drop table pg_catalog.u1853",
            "select count(*) from pg_class where relname like '%1853%'",
        ],
    )
    assert got == [
        "CREATE TABLE",
        "ALTER TABLE",
        [("t1853", "pg_catalog"), ("t1853_pkey", "pg_catalog")],
        "INSERT 0 1",
        "INSERT 0 1",
        "UPDATE 2",
        [(1,), (2,)],
        [("pg_catalog",)],
        ("0A000", "cannot move objects into or out of TOAST schema", None, None),
        "ALTER TABLE",
        [(1,), (2,)],
        "DROP TABLE",
        "CREATE TABLE",
        "ALTER TABLE",
        "DROP TABLE",
        [(0,)],
    ]
