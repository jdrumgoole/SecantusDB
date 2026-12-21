"""Regression and gap tests of the divergences found while working RP-1362
(`CREATE RULE` on a system catalog was accepted; fixed, its test is in
`test_rp_found_rp1217.py`): a rule on a relation that takes none was stored
or misreported (RP-1653, fixed); `ALTER RULE` looked for the rule before
its relation (RP-1654, fixed); the other DDL on a system catalog was
accepted (RP-1656, fixed); a role that did not own a table could change or drop
it (RP-1655, fixed: `test_rp_owner_checks.py` holds the rest); `public`
cannot hold a table of a catalog's name (RP-1657);
`CREATE RULE` does not find every relation of PostgreSQL's own, nor its
rules (RP-1658); and `COMMENT ON TABLE` of a catalog was a 42P01
(RP-1659, fixed).

An answer is `(sqlstate, message, position, detail)` for an error, or the
command tag. Each statement runs in a transaction that is rolled back,
after its setup, so nothing outlives it. The expected answers were measured
on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def answer(dsn: str, query: str, *setup: str) -> Any:
    """`query`'s answer after `setup`, all rolled back."""
    with psycopg.connect(dsn) as c:
        try:
            for s in setup:
                c.execute(s)
            try:
                cur = c.execute(query)
            except psycopg.Error as e:
                d = e.diag
                return (e.sqlstate, d.message_primary, d.statement_position, d.message_detail)
            return cur.statusmessage
        finally:
            c.rollback()


RELATIONS = (
    "create table t1362 (x int primary key)",
    "create index i1362 on t1362 (x)",
    "create sequence s1362",
    "create type c1362 as (a int)",
    "create materialized view m1362 as select 1 as x",
    "create foreign data wrapper w1362",
    "create server sv1362 foreign data wrapper w1362",
    "create foreign table f1362 (x int) server sv1362",
    "create rule r1 as on insert to t1362 do instead nothing",
    "create rule r2 as on insert to t1362 do instead nothing",
)


def cannot(rel: str, what: str) -> tuple[str, str, None, str]:
    return (
        "42809",
        f'relation "{rel}" cannot have rules',
        None,
        f"This operation is not supported for {what}.",
    )


# `transformRuleStmt` opens the relation with `table_openrv`, which takes no
# index or composite type; `DefineQueryRewrite` refuses the other relkinds.
CREATE_ON = {
    "t1362_pkey": ("42809", '"t1362_pkey" is an index', None, None),
    "i1362": ("42809", '"i1362" is an index', None, None),
    "c1362": ("42809", '"c1362" is a composite type', None, None),
    "s1362": cannot("s1362", "sequences"),
    "f1362": cannot("f1362", "foreign tables"),
    "m1362": ("0A000", "rules on materialized views are not supported", None, None),
}


@pytest.mark.backlog_fixed("RP-1653")
@pytest.mark.parametrize("rel", list(CREATE_ON))
def test_create_rule_on_a_relation_that_takes_none(dsn: str, rel: str) -> None:
    """A rule on a sequence was stored, and an index or composite type was
    a relation that does not exist."""
    query = f"create rule r as on insert to {rel} do instead nothing"
    assert answer(dsn, query, *RELATIONS) == CREATE_ON[rel]


# `RangeVarCallbackForRenameRule` checks the relation; `RenameRewriteRule`
# then looks the old name up before the new one.
RENAMES = {
    "alter rule r on nosuch1362 rename to z": (
        "42P01",
        'relation "nosuch1362" does not exist',
        None,
        None,
    ),
    "alter rule r on pg_class rename to z": (
        "42501",
        'permission denied: "pg_class" is a system catalog',
        None,
        None,
    ),
    "alter rule r on pg_tables rename to z": (
        "42704",
        'rule "r" for relation "pg_tables" does not exist',
        None,
        None,
    ),
    "alter rule r on t1362_pkey rename to z": cannot("t1362_pkey", "indexes"),
    "alter rule r on i1362 rename to z": cannot("i1362", "indexes"),
    "alter rule r on s1362 rename to z": cannot("s1362", "sequences"),
    "alter rule r on c1362 rename to z": cannot("c1362", "composite types"),
    "alter rule r on m1362 rename to z": cannot("m1362", "materialized views"),
    "alter rule r on f1362 rename to z": cannot("f1362", "foreign tables"),
    "alter rule nosuch on t1362 rename to r2": (
        "42704",
        'rule "nosuch" for relation "t1362" does not exist',
        None,
        None,
    ),
    "alter rule r1 on t1362 rename to r2": (
        "42710",
        'rule "r2" for relation "t1362" already exists',
        None,
        None,
    ),
    "alter rule r1 on t1362 rename to r3": "ALTER RULE",
}


@pytest.mark.backlog_fixed("RP-1654")
@pytest.mark.parametrize("query", list(RENAMES))
def test_alter_rule_checks_its_relation_first(dsn: str, query: str) -> None:
    """Every relation but the rule's own was a missing rule, and the new
    name was checked before the old one."""
    assert answer(dsn, query, *RELATIONS) == RENAMES[query]


CATALOG_DDL = [
    "alter table pg_class add column y int",
    "alter table pg_class rename to z1362",
    "alter table pg_class enable rule r",
    "alter table pg_class enable row level security",
    "drop table pg_class",
    "truncate pg_class",
    "create index on pg_class (relname)",
    "create policy p1362 on pg_class",
    "create statistics st1362 on relname, relkind from pg_class",
]


@pytest.mark.backlog_fixed("RP-1656")
@pytest.mark.parametrize("query", CATALOG_DDL)
def test_ddl_on_a_system_catalog_refused(dsn: str, query: str) -> None:
    """Each was accepted; it is refused for a superuser too
    (`allow_system_table_mods`)."""
    assert answer(dsn, query) == (
        "42501",
        'permission denied: "pg_class" is a system catalog',
        None,
        None,
    )


OWNED = (
    "create role u1362",
    "create table t1362 (x int)",
    "create view v1362 as select 1 as x",
    "create rule r1 as on insert to t1362 do instead nothing",
    "set local role u1362",
)
NOT_OWNER = {
    "drop table t1362": "table t1362",
    "alter table t1362 add column y int": "table t1362",
    "alter table t1362 rename to z1362": "table t1362",
    "create index on t1362 (x)": "table t1362",
    "create policy p1362 on t1362": "table t1362",
    "comment on table t1362 is 'x'": "table t1362",
    "create rule r as on insert to t1362 do instead nothing": "table t1362",
    "create rule r as on insert to v1362 do instead nothing": "view v1362",
    "alter rule r1 on t1362 rename to r2": "table t1362",
    "drop rule r1 on t1362": "relation t1362",
}


@pytest.mark.backlog_fixed("RP-1655")
@pytest.mark.parametrize("query", list(NOT_OWNER))
def test_ddl_needs_the_tables_owner(dsn: str, query: str) -> None:
    """A role that neither owns the relation nor is a superuser is 42501
    (`aclcheck_error(ACLCHECK_NOT_OWNER, ...)`)."""
    got = answer(dsn, query, *OWNED)
    assert got == ("42501", f"must be owner of {NOT_OWNER[query]}", None, None)


PUBLIC_CATALOG = {
    "select 1 from public.pg_class limit 1": (
        "42P01",
        'relation "public.pg_class" does not exist',
        "15",
        None,
    ),
    "alter rule r on public.pg_class rename to z": (
        "42P01",
        'relation "public.pg_class" does not exist',
        None,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1657")
@pytest.mark.parametrize("query", list(PUBLIC_CATALOG))
def test_public_does_not_hold_the_catalogs(dsn: str, query: str) -> None:
    """`public.pg_class` was read as the catalog; it is a name in `public`,
    which has none."""
    assert answer(dsn, query) == PUBLIC_CATALOG[query]


@pytest.mark.backlog_fixed("RP-1657")
def test_public_can_hold_a_catalogs_name(dsn: str) -> None:
    """`public` could hold no table of a catalog's name (42P07)."""
    assert answer(dsn, "create table public.pg_class (x int)") == "CREATE TABLE"


# Each statement in turn, in one transaction rolled back after, against what
# PostgreSQL 15.20 answered (a private cluster, 2026-12-21). The `public`
# table and the catalog stay apart: the catalog is found first while
# `pg_catalog` leads the path, the table while `public` is named before it.
PUBLIC_PG_CLASS = [
    ("create table public.pg_class (x int)", "CREATE TABLE"),
    ("insert into public.pg_class values (7)", "INSERT 0 1"),
    ("select x from public.pg_class", [(7,)]),
    ("select count(*) > 10 from pg_class", [(True,)]),
    (
        "select n.nspname, c.relkind from pg_catalog.pg_class c join pg_namespace n"
        " on n.oid = c.relnamespace where relname = 'pg_class' order by 1",
        [("pg_catalog", "r"), ("public", "r")],
    ),
    ("select 'public.pg_class'::regclass::text", [("public.pg_class",)]),
    ("select 'pg_class'::regclass::oid", [(1259,)]),
    ("set local search_path = public, pg_catalog", "SET"),
    ("select * from pg_class", [(7,)]),
    ("select 'pg_class'::regclass::text", [("pg_class",)]),
    ("set local search_path = public", "SET"),
    ("update public.pg_class set x = 8", "UPDATE 1"),
    ("alter table public.pg_class add column y int", "ALTER TABLE"),
    ("create index on public.pg_class (x)", "CREATE INDEX"),
    (
        "select relname from pg_catalog.pg_class where relname like 'pg_class_x%'",
        [("pg_class_x_idx",)],
    ),
    ("create view v as select * from public.pg_class", "CREATE VIEW"),
    ("select * from v", [(8, None)]),
    (
        "select pg_get_viewdef('v')",
        [(" SELECT pg_class.x,\n    pg_class.y\n   FROM public.pg_class;",)],
    ),
    ("drop table public.pg_class cascade", "DROP TABLE"),
    ("select count(*) from pg_catalog.pg_class where relname = 'pg_class'", [(1,)]),
]


@pytest.mark.backlog_fixed("RP-1657")
def test_public_table_of_a_catalogs_name_kept_apart(dsn: str) -> None:
    """A `public.pg_class` is read, written, altered, indexed, viewed and
    dropped as itself, while `pg_class` still finds the catalog (RP-1657)."""
    got = []
    with psycopg.connect(dsn) as c:
        try:
            for q, _ in PUBLIC_PG_CLASS:
                cur = c.execute(q)
                got.append(cur.fetchall() if cur.description else cur.statusmessage)
        finally:
            c.rollback()
    assert got == [want for _, want in PUBLIC_PG_CLASS]


SYSTEM_RELATIONS = {
    "create rule r as on insert to information_schema.tables do instead nothing": "CREATE RULE",
    "create rule r as on insert to pg_class_oid_index do instead nothing": (
        "42809",
        '"pg_class_oid_index" is an index',
        None,
        None,
    ),
    "create rule r as on insert to pg_toast.pg_toast_1255 do instead nothing": cannot(
        "pg_toast_1255", "TOAST tables"
    ),
    "create rule pg_settings_u as on update to pg_settings do also nothing": (
        "42710",
        'rule "pg_settings_u" for relation "pg_settings" already exists',
        None,
        None,
    ),
    "drop rule pg_settings_u on pg_settings": "DROP RULE",
}


@pytest.mark.backlog_fixed("RP-1658")
@pytest.mark.parametrize("query", list(SYSTEM_RELATIONS))
def test_rule_on_postgresqls_own_relation(dsn: str, query: str) -> None:
    """`information_schema`'s views, the catalogs' indexes and TOAST tables
    were relations no rule could name (42P01), and `pg_settings`' rules
    were not found by name."""
    assert answer(dsn, query) == SYSTEM_RELATIONS[query]


@pytest.mark.backlog_fixed("RP-1658")
def test_system_rule_drop_and_recreate_in_pg_rewrite(dsn: str) -> None:
    """A dropped `initdb` rule leaves `pg_rewrite`, one recreated in its
    place is listed as written, and a rule on `information_schema.tables`
    names it, as on PostgreSQL 15.20."""
    q = (
        "select rulename, is_instead from pg_rewrite"
        " where ev_class = 'pg_settings'::regclass order by 1"
    )
    drop = "drop rule pg_settings_u on pg_settings"
    assert rows(dsn, q, drop) == [("_RETURN", True), ("pg_settings_n", True)]
    assert rows(
        dsn, q, drop, "create rule pg_settings_u as on update to pg_settings do also nothing"
    ) == [("_RETURN", True), ("pg_settings_n", True), ("pg_settings_u", False)]
    assert rows(
        dsn,
        "select ev_class::regclass::text from pg_rewrite where rulename = 'r'",
        "create rule r as on insert to information_schema.tables do instead nothing",
    ) == [("information_schema.tables",)]


@pytest.mark.backlog_fixed("RP-1659")
def test_comment_on_a_catalog(dsn: str) -> None:
    """A catalog's owner may comment on it: no catalog check there. It was
    42P01."""
    assert answer(dsn, "comment on table pg_class is 'x'") == "COMMENT"


def rows(dsn: str, query: str, *setup: str) -> list[tuple[Any, ...]]:
    """`query`'s rows after `setup`, all rolled back."""
    with psycopg.connect(dsn) as c:
        try:
            for s in setup:
                c.execute(s)
            return c.execute(query).fetchall()
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-1659")
def test_catalog_comment_reads_back(dsn: str) -> None:
    """A catalog's and its column's comment are keyed by oid and attnum in
    `pg_description`, as PostgreSQL 15.20 keeps them."""
    setup = (
        "comment on table pg_class is 'x'",
        "comment on column pg_class.relname is 'y'",
        "comment on table pg_catalog.pg_proc is 'z'",
    )
    assert rows(
        dsn,
        "select obj_description('pg_class'::regclass, 'pg_class'),"
        " col_description('pg_class'::regclass, 2)",
        *setup,
    ) == [("x", "y")]
    assert rows(
        dsn,
        "select classoid::regclass::text, objoid::int, objsubid, description"
        " from pg_description where objoid in (1259, 1255) order by 2, 3",
        *setup,
    ) == [("pg_class", 1255, 0, "z"), ("pg_class", 1259, 0, "x"), ("pg_class", 1259, 2, "y")]
    assert rows(
        dsn,
        "select obj_description('pg_class'::regclass, 'pg_class')",
        "comment on table pg_class is 'x'",
        "comment on table pg_class is null",
    ) == [(None,)]


@pytest.mark.backlog_fixed("RP-1659")
def test_catalog_comment_errors(dsn: str) -> None:
    """A missing column of a catalog is 42703; a role that does not own the
    catalog is 42501, as on PostgreSQL 15.20."""
    assert answer(dsn, "comment on column pg_class.nosuch is 'y'") == (
        "42703",
        'column "nosuch" of relation "pg_class" does not exist',
        None,
        None,
    )
    assert answer(
        dsn,
        "comment on table pg_class is 'x'",
        "create role r1659",
        "set role r1659",
    ) == ("42501", "must be owner of table pg_class", None, None)
