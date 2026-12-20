"""Regression tests of what was found while working RP-1579 (a failed ALTER
TABLE left its first action's rows rewritten): DDL that half-applied, or
silently did less than PostgreSQL, outside a transaction block.

The expected answers were measured on a private PostgreSQL 15.20 cluster
(2026-12-20), on the same statements.
"""

from __future__ import annotations

import re
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

CLEAN = (
    "drop schema if exists q_sc cascade",
    "drop schema if exists q_role1 cascade",
    "drop materialized view if exists q_mv1",
    "drop table if exists q_s, q_t9 cascade",
    "drop type if exists q_e1, q_e2",
)


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.fixture
def conn(dsn: str) -> Iterator[psycopg.Connection]:
    with psycopg.connect(dsn, autocommit=True) as c:
        for s in CLEAN:
            c.execute(s)
        try:
            yield c
        finally:
            c.execute("rollback")
            for s in CLEAN:
                c.execute(s)


def _simple(c: psycopg.Connection, sql: str) -> tuple[str, str]:
    """`(SQLSTATE or "ok", primary message)` of `sql` sent as a simple query."""
    r = c.pgconn.exec_(sql.encode())
    code = r.error_field(ord("C"))
    msg = r.error_field(ord("M"))
    return (code or b"ok").decode(), (msg or b"").decode()


def _rows(c: psycopg.Connection) -> list[tuple[int, int, int]]:
    return c.execute("select * from q_s order by b").fetchall()


def _setup_keyed(c: psycopg.Connection) -> None:
    c.execute("create table q_s (a int, b int, v int, primary key (a, b))")
    c.execute("insert into q_s values (1, 2, 3), (1, 3, 3)")


@pytest.mark.backlog_fixed("RP-1579")
@pytest.mark.parametrize("protocol", ["simple", "extended"])
@pytest.mark.parametrize(
    "alter",
    [
        "alter table q_s drop constraint q_s_pkey, add primary key (v)",
        "alter table q_s drop constraint q_s_pkey, add constraint q_k check (v > 5)",
        "alter table q_s drop constraint q_s_pkey, add primary key (a)",
    ],
)
def test_a_failed_alter_table_changes_nothing(
    conn: psycopg.Connection, protocol: str, alter: str
) -> None:
    """Dropping the key rewrites the rows; the next action's failure takes
    that rewrite back with it, in either protocol, as on 15.20."""
    _setup_keyed(conn)
    if protocol == "simple":
        code, _ = _simple(conn, alter)
    else:
        with pytest.raises(psycopg.Error) as e:
            conn.execute(alter)
        code = e.value.sqlstate or ""
    assert code in ("23505", "23514")
    assert _rows(conn) == [(1, 2, 3), (1, 3, 3)]
    with pytest.raises(psycopg.errors.UniqueViolation) as dup:
        conn.execute("insert into q_s values (1, 2, 9)")
    assert dup.value.diag.message_detail == "Key (a, b)=(1, 2) already exists."


@pytest.mark.backlog_fixed("RP-1579")
def test_a_multi_action_alter_table_that_succeeds(conn: psycopg.Connection) -> None:
    _setup_keyed(conn)
    conn.execute(
        "alter table q_s drop constraint q_s_pkey, add primary key (b, v),"
        " add column z int default 4"
    )
    assert conn.execute("select * from q_s order by b").fetchall() == [
        (1, 2, 3, 4),
        (1, 3, 3, 4),
    ]
    assert conn.execute(
        "select conname, pg_get_constraintdef(oid) from pg_constraint"
        " where conrelid = 'q_s'::regclass"
    ).fetchall() == [("q_s_pkey", "PRIMARY KEY (b, v)")]


@pytest.mark.backlog_fixed("RP-1579")
def test_a_failed_refresh_keeps_the_views_rows(conn: psycopg.Connection) -> None:
    """15.20 keeps 5, 10, 10; the refresh used to empty the view first."""
    conn.execute("create table q_s (a int primary key, b int)")
    conn.execute("insert into q_s values (1, 1), (2, 1), (3, 2)")
    conn.execute("create materialized view q_mv1 as select 10 / b as q from q_s")
    conn.execute("update q_s set b = 0 where a = 3")
    assert _simple(conn, "refresh materialized view q_mv1")[0] == "22012"
    assert conn.execute("select q from q_mv1 order by q").fetchall() == [(5,), (10,), (10,)]


ELEMENT_LIST = (
    "select n.nspname || '.' || c.relname || ':' || c.relkind::text"
    " || coalesce(':' || array_to_string(c.relacl, '|'), '')"
    " from pg_class c join pg_namespace n on n.oid = c.relnamespace"
    " where nspname in ('q_sc', 'q_role1') or relname = 'q_t9' order by 1"
)

SCHEMA_CASES = [
    (
        "create schema q_sc create table q_t2 (a int)"
        " create view q_v as select a from q_t2 create index q_ix on q_t2 (a)",
        ("ok", ""),
        ["q_sc.q_ix:i", "q_sc.q_t2:r", "q_sc.q_v:v"],
    ),
    # Written before the table it reads: tables run before views.
    (
        "create schema q_sc create view q_v as select a from q_t2 create table q_t2 (a int)",
        ("ok", ""),
        ["q_sc.q_t2:r", "q_sc.q_v:v"],
    ),
    (
        "create schema q_sc create sequence q_sq create table q_t2 (a int default nextval('q_sq'))",
        ("ok", ""),
        ["q_sc.q_sq:S", "q_sc.q_t2:r"],
    ),
    (
        "create schema q_sc create table public.q_t9 (a int)",
        (
            "42P15",
            "CREATE specifies a schema (public) different from the one being created (q_sc)",
        ),
        [],
    ),
    (
        "create schema q_sc create table q_t2 (a int)"
        " create table q_t3 (b int references q_nonexist(x))",
        ("42P01", 'relation "q_nonexist" does not exist'),
        [],
    ),
    (
        "create schema q_sc create table q_t2 (a int primary key)"
        " create table q_t3 (b int references q_t2(a))",
        ("ok", ""),
        ["q_sc.q_t2:r", "q_sc.q_t2_pkey:i", "q_sc.q_t3:r"],
    ),
    (
        "create schema q_sc create table q_t2 (a int) grant select on q_t2 to public",
        ("ok", ""),
        ["q_sc.q_t2:r:postgres=arwdDxt/postgres|=r/postgres"],
    ),
    (
        "create schema q_sc create table q_sc.q_t2 (a int)",
        ("ok", ""),
        ["q_sc.q_t2:r"],
    ),
]


@pytest.mark.backlog_fixed("RP-1579")
@pytest.mark.parametrize("in_block", [False, True], ids=["autocommit", "block"])
@pytest.mark.parametrize(("sql", "answer", "made"), SCHEMA_CASES)
def test_create_schema_runs_its_elements(
    conn: psycopg.Connection,
    in_block: bool,
    sql: str,
    answer: tuple[str, str],
    made: list[str],
) -> None:
    """The elements used to be dropped without a word: the schema was made
    and nothing in it. They run as `transformCreateSchemaStmt` orders them,
    each named in the new schema, and one failing takes the schema too."""
    if in_block:
        conn.execute("begin")
    got = _simple(conn, sql)
    if in_block:
        conn.pgconn.exec_(b"commit")
    assert got == answer
    assert [r[0] for r in conn.execute(ELEMENT_LIST).fetchall()] == made
    schemas = conn.execute("select count(*) from pg_namespace where nspname = 'q_sc'").fetchone()
    assert schemas == (1 if answer[0] == "ok" else 0,)


@pytest.mark.backlog_fixed("RP-1579")
def test_create_schema_authorization_runs_its_elements(conn: psycopg.Connection) -> None:
    conn.execute("drop role if exists q_role1")
    conn.execute("create role q_role1")
    try:
        assert _simple(conn, "create schema authorization q_role1 create table q_t2 (a int)") == (
            "ok",
            "",
        )
        assert [r[0] for r in conn.execute(ELEMENT_LIST).fetchall()] == ["q_role1.q_t2:r"]
    finally:
        conn.execute("drop schema if exists q_role1 cascade")
        conn.execute("drop role q_role1")


@pytest.mark.backlog_fixed("RP-1579")
def test_an_enum_label_repeated_is_a_duplicate_key(conn: psycopg.Connection) -> None:
    """`EnumValuesCreate` inserts each label; `pg_enum`'s unique index
    refuses the second `a`. The type was accepted with both."""
    with pytest.raises(psycopg.errors.UniqueViolation) as e:
        conn.execute("create type q_e1 as enum ('a', 'b', 'a')")
    d = e.value.diag
    assert d.message_primary == (
        'duplicate key value violates unique constraint "pg_enum_typid_label_index"'
    )
    assert re.fullmatch(
        r"Key \(enumtypid, enumlabel\)=\(\d+, a\) already exists\.", d.message_detail or ""
    )
    assert (d.schema_name, d.table_name, d.constraint_name) == (
        "pg_catalog",
        "pg_enum",
        "pg_enum_typid_label_index",
    )
    assert conn.execute("select count(*) from pg_type where typname = 'q_e1'").fetchone() == (0,)


@pytest.mark.backlog_fixed("RP-1579")
def test_an_enum_label_over_63_bytes_is_refused(conn: psycopg.Connection) -> None:
    label = "x" * 64
    with pytest.raises(psycopg.Error) as e:
        conn.execute(f"create type q_e2 as enum ('{label}')")
    assert e.value.sqlstate == "42602"
    assert e.value.diag.message_primary == f'invalid enum label "{label}"'
    assert e.value.diag.message_detail == "Labels must be 63 bytes or less."
