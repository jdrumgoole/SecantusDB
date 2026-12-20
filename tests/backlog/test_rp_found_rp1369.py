"""Tests of RP-1369 (a composite type `public` holds was still reached as a
relation with `public` off the search path) and of what was found while
working it: RP-1677 (a utility statement that finds its relation by name
reached, and changed, `public`'s), RP-1678 (a statement the server runs
itself was looked up through the session's path, so it changed another
table of the name), RP-1679 (`RENAME CONSTRAINT` ignored IF EXISTS),
RP-1681, RP-1682 (a composite type was not found as the relation it
is), RP-1683, and RP-1680 (a policy and the row-security flag stayed with
the table's old name after its DROP or rename).

An answer is the rows for a query, the command tag for a statement that
returns none, or `(sqlstate, message, position)` for an error. The
expected answers were measured on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DROP = [
    "reset search_path",
    "drop publication if exists pub1369",
    "drop schema if exists s1369 cascade",
    "drop table if exists public.part1369, public.p1369, public.t1369, public.log1369 cascade",
    "drop view if exists public.v1369",
    "drop sequence if exists public.q1369",
    "drop function if exists public.tf1369() cascade",
    "drop type if exists public.c1369 cascade",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for q in _DROP:
            c.execute(q)


def answers(dsn: str, setup: list[str], statements: list[str]) -> list[Any]:
    """Each statement's answer, after `_DROP`, `create schema s1369` and
    `setup` (none of which may fail)."""
    out: list[Any] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, "create schema s1369", *setup]:
            c.execute(q)
        for q in statements:
            try:
                cur = c.execute(q)
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
            except psycopg.Error as e:
                out.append((e.sqlstate, e.diag.message_primary, e.diag.statement_position))
    return out


# The position PostgreSQL reports for the composite `public` hides.
HIDDEN_COMPOSITE = {
    "select * from c1369": "15",
    "insert into c1369 values (1)": "13",
    "update c1369 set a = 1": "8",
    "delete from c1369": "13",
    "truncate c1369": None,
    "create index on c1369 (a)": None,
    "grant select on c1369 to public": None,
    "comment on table c1369 is 'x'": None,
    "alter table c1369 add column b int": None,
    "create rule r1369 as on insert to c1369 do nothing": None,
    "create table s1369.k (like c1369)": "28",
    "create table s1369.k () inherits (c1369)": None,
}


@pytest.mark.backlog_fixed("RP-1369")
@pytest.mark.parametrize("query", HIDDEN_COMPOSITE)
def test_hidden_composite_is_no_relation(dsn: str, query: str) -> None:
    """Was 42809 `"c1369" is a composite type`: the lookup the path had
    failed was made again by the bare key."""
    got = answers(dsn, ["create type public.c1369 as (a int)", "set search_path = s1369"], [query])
    assert got == [("42P01", 'relation "c1369" does not exist', HIDDEN_COMPOSITE[query])]


@pytest.mark.backlog_fixed("RP-1369")
def test_qualified_composite_off_path(dsn: str) -> None:
    """Named with its schema it is still found, and still no table; a
    missing one is a missing relation (it was 42704 for a type)."""
    got = answers(
        dsn,
        ["create type public.c1369 as (a int)", "set search_path = s1369"],
        [
            "truncate public.nosuch1369",
            "alter type public.c1369 rename attribute a to b",
            "alter type public.c1369 add attribute z int",
            "alter type nosuch1369 rename attribute a to b",
            "alter type s1369.nosuch rename attribute a to b",
        ],
    )
    assert got == [
        ("42P01", 'relation "public.nosuch1369" does not exist', None),
        "ALTER TYPE",
        "ALTER TYPE",
        ("42P01", 'relation "nosuch1369" does not exist', None),
        ("42P01", 'relation "s1369.nosuch" does not exist', None),
    ]


BY_NAME_SETUP = [
    "create table public.t1369 (a int primary key, b int)",
    "create view public.v1369 as select 1 as a",
    "create sequence public.q1369",
    "create table public.p1369 (a int) partition by range (a)",
    "create table s1369.child (a int, b int)",
    "create publication pub1369",
    "set search_path = s1369",
]

# Each statement, and the relation PostgreSQL does not find.
BY_NAME = {
    "alter table t1369 rename column a to z": "t1369",
    "alter table t1369 rename to z1369": "t1369",
    "alter table t1369 rename constraint t1369_pkey to z1369": "t1369",
    "alter view v1369 rename to z1369": "v1369",
    "alter view v1369 rename column a to z": "v1369",
    "alter sequence q1369 rename to z1369": "q1369",
    "alter sequence q1369 restart with 5": "q1369",
    "alter index t1369_pkey rename to z1369": "t1369_pkey",
    "create policy pol1369 on t1369": "t1369",
    "alter policy pol1369 on t1369 using (true)": "t1369",
    "alter policy if exists pol1369 on t1369 rename to z1369": "t1369",
    "create statistics s1369.st on a, b from t1369": "t1369",
    "alter publication pub1369 add table t1369": "t1369",
    "create table s1369.k () inherits (t1369)": "t1369",
    "create table s1369.k partition of p1369 for values from (1) to (2)": "p1369",
    "alter table public.p1369 attach partition t1369 for values from (1) to (2)": "t1369",
    "create table s1369.k (a int references t1369)": "t1369",
    "alter table s1369.child add foreign key (a) references t1369": "t1369",
    "reindex table t1369": "t1369",
    "create rule r1369 as on insert to t1369 do nothing": "t1369",
}


@pytest.mark.backlog_fixed("RP-1677")
@pytest.mark.parametrize("query", BY_NAME)
def test_by_name_statement_misses_public_off_path(dsn: str, query: str) -> None:
    """Each changed `public`'s relation (the rule's error had a position)."""
    got = answers(dsn, BY_NAME_SETUP, [query])
    assert got == [("42P01", f'relation "{BY_NAME[query]}" does not exist', None)]


@pytest.mark.backlog_fixed("RP-1677")
def test_if_exists_skips_public_off_path(dsn: str) -> None:
    """Under IF EXISTS the statement is skipped, and changes nothing
    (`ADD COLUMN` was 42P01, the rest changed `public`'s relation)."""
    got = answers(
        dsn,
        BY_NAME_SETUP,
        [
            "alter table if exists t1369 add column z int",
            "alter table if exists t1369 rename column a to z",
            "alter table if exists t1369 rename to z1369",
            "alter sequence if exists q1369 restart with 5",
            "alter sequence if exists q1369 rename to z1369",
            "alter view if exists v1369 rename to z1369",
            "alter index if exists t1369_pkey rename to z1369",
            "select * from public.t1369",
            "select a from public.v1369",
            "select last_value from public.q1369",
            "select 'public.t1369_pkey'::regclass::text",
        ],
    )
    assert got == [
        "ALTER TABLE",
        "ALTER TABLE",
        "ALTER TABLE",
        "ALTER SEQUENCE",
        "ALTER SEQUENCE",
        "ALTER VIEW",
        "ALTER INDEX",
        [],
        [(1,)],
        [(1,)],
        [("public.t1369_pkey",)],
    ]


@pytest.mark.backlog_fixed("RP-1677")
def test_if_not_exists_looks_nothing_up(dsn: str) -> None:
    """CREATE TABLE IF NOT EXISTS of a table that exists is skipped before
    the relations it names are looked up."""
    got = answers(
        dsn,
        BY_NAME_SETUP,
        [
            "create table if not exists s1369.child (a int references t1369)",
            "create table if not exists s1369.child (like t1369)",
            "create table if not exists s1369.child () inherits (t1369)",
        ],
    )
    assert got == ["CREATE TABLE"] * 3


@pytest.mark.backlog_fixed("RP-1679")
def test_rename_constraint_if_exists(dsn: str) -> None:
    """It was 42P01."""
    got = answers(
        dsn,
        [],
        ["alter table if exists nosuch1369 rename constraint x to y"],
    )
    assert got == ["ALTER TABLE"]


# `s1369` holds tables of the names too, or does not.
SHADOW = [[], ["create table s1369.t1369 (a int, k int)", "insert into s1369.t1369 values (1, 2)"]]
TYPED = [
    "create type public.c1369 as (a int)",
    "create table public.t1369 of public.c1369",
    "insert into public.t1369 values (7)",
]
TYPED_ALTER = {
    "alter type public.c1369 rename attribute a to b cascade": ["b"],
    "alter type public.c1369 add attribute z int cascade": ["a", "z"],
    "alter type public.c1369 drop attribute a cascade": [],
    "drop type public.c1369 cascade": None,
}


@pytest.mark.backlog_fixed("RP-1678")
@pytest.mark.parametrize("shadow", SHADOW, ids=["hidden", "shadowed"])
@pytest.mark.parametrize("query", TYPED_ALTER)
def test_cascade_reaches_the_typed_table(dsn: str, query: str, shadow: list[str]) -> None:
    """The cascade to a typed table was 42P01, or altered (DROP TYPE:
    dropped) the table of its name the path found first."""
    columns = (
        "select attname::text from pg_attribute where attrelid = to_regclass('{}')"
        " and attnum > 0 and not attisdropped order by attnum"
    )
    got = answers(
        dsn,
        [*TYPED, *shadow, "set search_path = s1369"],
        [
            query,
            "select to_regclass('public.t1369') is null",
            columns.format("public.t1369"),
            columns.format("s1369.t1369"),
        ],
    )
    left = TYPED_ALTER[query]
    assert got == [
        query.split(" public")[0].upper(),
        [(left is None,)],
        [(c,) for c in left or []],
        [("a",), ("k",)] if shadow else [],
    ]


PARTITIONED = [
    "create table public.p1369 (a int) partition by range (a)",
    "create table public.part1369 partition of public.p1369 for values from (0) to (10)",
    "insert into public.p1369 values (1)",
]
PARTITION_SHADOW = [
    [],
    ["create table s1369.p1369 (a int)", "insert into s1369.p1369 values (1), (2)"],
]
PARTITION_DDL = {
    "truncate public.part1369": "TRUNCATE TABLE",
    "drop table public.part1369": "DROP TABLE",
    "alter table public.p1369 detach partition public.part1369": "ALTER TABLE",
    "delete from public.part1369": "DELETE 1",
}


@pytest.mark.backlog_fixed("RP-1678")
@pytest.mark.parametrize("shadow", PARTITION_SHADOW, ids=["hidden", "shadowed"])
@pytest.mark.parametrize("query", PARTITION_DDL)
def test_partition_statement_reaches_its_parent(dsn: str, query: str, shadow: list[str]) -> None:
    """TRUNCATE, DROP and DETACH of a partition were 42P01, or deleted the
    rows of the table of its parent's name the path found first; a write
    through a partition did too."""
    rows = ["select a from s1369.p1369 order by a"] if shadow else []
    got = answers(
        dsn,
        [*PARTITIONED, *shadow, "set search_path = s1369"],
        ["select a from public.part1369", query, "select a from public.p1369", *rows],
    )
    assert got == [[(1,)], PARTITION_DDL[query], [], *([[(1,), (2,)]] if shadow else [])]


@pytest.mark.backlog_fixed("RP-1678")
@pytest.mark.parametrize("shadow", SHADOW, ids=["hidden", "shadowed"])
def test_other_internal_statements_reach_the_stored_relation(dsn: str, shadow: list[str]) -> None:
    """An expression's DEFAULT, CLUSTER, a transition table and a view's
    columns."""
    got = answers(
        dsn,
        [
            "create table public.t1369 (a int primary key, b text default upper('x'))",
            "create table public.log1369 (n bigint)",
            "create function public.tf1369() returns trigger language plpgsql as"
            " $$ begin insert into public.log1369 select count(*) from newt;"
            " return null; end $$",
            "create trigger tr after insert on public.t1369 referencing new table as newt"
            " for each statement execute function public.tf1369()",
            "create view public.v1369 as select 1 as x, 2 as y",
            *shadow,
            *(["create table s1369.v1369 (other int)"] if shadow else []),
            "set search_path = s1369",
        ],
        [
            "insert into public.t1369 (a) values (1), (2)",
            "select * from public.t1369 order by a",
            "select n from public.log1369",
            "cluster public.t1369 using t1369_pkey",
            "select indisclustered from pg_index where indexrelid = 'public.t1369_pkey'::regclass",
            "select attname::text from pg_attribute"
            " where attrelid = 'public.v1369'::regclass and attnum > 0 order by attnum",
        ],
    )
    assert got == [
        "INSERT 0 2",
        [(1, "X"), (2, "X")],
        [(2,)],
        "CLUSTER",
        [(True,)],
        [("x",), ("y",)],
    ]


@pytest.mark.backlog_fixed("RP-1680")
def test_policy_follows_its_table(dsn: str) -> None:
    """A policy went with its table's DROP and followed its rename (it was
    left keyed by the old name)."""
    policies = "select polrelid::regclass::text from pg_policy where polname = 'pol1369'"
    got = answers(
        dsn,
        [
            "drop policy if exists pol1369 on t1369",
            "create table t1369 (a int)",
            "create policy pol1369 on t1369",
        ],
        [
            "alter table t1369 rename to p1369",
            policies,
            "drop table p1369",
            policies,
        ],
    )
    assert got == ["ALTER TABLE", [("p1369",)], "DROP TABLE", []]


REGCLASS = {
    "select to_regclass('t1369')::text": [(None,)],
    "select pg_relation_size('t1369')": ("42P01", 'relation "t1369" does not exist', "25"),
    "create table public.p1369 (a int primary key, b int references p1369)": (
        "42P01",
        'relation "p1369" does not exist',
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1681")
@pytest.mark.parametrize("query", REGCLASS)
def test_name_still_reaching_public_off_path(dsn: str, query: str) -> None:
    """Each looked its bare name up through the path."""
    got = answers(dsn, ["create table public.t1369 (a int)", "set search_path = s1369"], [query])
    assert got == [REGCLASS[query]]


COMPOSITE = {
    "alter table c1369 rename column a to b": "ALTER TABLE",
    "alter table c1369 rename to p1369": ("42809", '"c1369" is a composite type', None),
    "truncate c1369": ("42809", '"c1369" is not a table', None),
    "comment on table c1369 is 'x'": ("42809", '"c1369" is not a table', None),
    "grant select on c1369 to public": ("42809", '"c1369" is a composite type', None),
    "create policy pol1369 on c1369": ("42809", '"c1369" is not a table', None),
    "alter sequence c1369 restart": ("42809", '"c1369" is not a sequence', None),
    "create table s1369.k (like c1369)": "CREATE TABLE",
    "alter type t1369 rename attribute a to b": "ALTER TYPE",
    "alter type v1369 add attribute z int": ("42809", '"v1369" is not a composite type', None),
    "alter type c1369 add attribute z nosuch1369": (
        "42704",
        'type "nosuch1369" does not exist',
        "34",
    ),
}


@pytest.mark.backlog_fixed("RP-1682")
@pytest.mark.parametrize("query", COMPOSITE)
def test_composite_type_as_a_relation(dsn: str, query: str) -> None:
    """Was 42P01 for most, and 42809 `is a composite type` for LIKE and
    TRUNCATE: a composite type was not found as the relation of relkind
    `c` it is, nor did ALTER TYPE's attribute forms take another
    relation's name."""
    got = answers(
        dsn,
        [
            "create type public.c1369 as (a int)",
            "create table public.t1369 (a int)",
            "create view public.v1369 as select 1 as a",
        ],
        [query],
    )
    assert got == [COMPOSITE[query]]


# The rest of what a composite type answers as a relation, measured on
# PostgreSQL 15.20 while working RP-1682.
COMPOSITE_MORE = {
    "analyze c1369": "ANALYZE",
    "vacuum c1369": "VACUUM",
    "cluster c1369": ("42809", '"c1369" is not a table or materialized view', None),
    "reindex table c1369": ("42809", '"c1369" is not a table or materialized view', None),
    "create trigger g1369 before insert on c1369 for each row "
    "execute function suppress_redundant_updates_trigger()": (
        "42809",
        '"c1369" is a composite type',
        None,
    ),
    "alter table c1369 add column z int": ("42809", '"c1369" is a composite type', None),
}


@pytest.mark.backlog_fixed("RP-1682")
@pytest.mark.parametrize("query", COMPOSITE_MORE)
def test_composite_type_as_a_relation_more(dsn: str, query: str) -> None:
    """The statements RP-1682's prose named beyond its first gap test."""
    got = answers(dsn, ["create type public.c1369 as (a int)"], [query])
    assert got == [COMPOSITE_MORE[query]]


@pytest.mark.backlog_fixed("RP-1683")
@pytest.mark.parametrize(
    "query",
    [
        "alter type nosch1369.c add attribute z int",
        "alter type nosch1369.c rename attribute a to b",
        "alter table nosch1369.t add column z int",
        "alter table nosch1369.t rename to x",
        "alter sequence nosch1369.q restart",
        "create policy p on nosch1369.t",
    ],
)
def test_by_name_statement_of_a_missing_schema(dsn: str, query: str) -> None:
    """`RangeVarGetRelid` without `missing_ok` found the schema first, as here now."""
    assert answers(dsn, [], [query]) == [("3F000", 'schema "nosch1369" does not exist', None)]


@pytest.mark.backlog_fixed("RP-1680")
def test_row_security_follows_its_table(dsn: str) -> None:
    """`relrowsecurity` is the table's own `pg_class` column: it follows a
    rename, and a new table of a dropped one's name starts without it."""
    flag = "select relrowsecurity from pg_class where oid = to_regclass('{}')"
    got = answers(
        dsn,
        ["create table t1369 (a int)", "alter table t1369 enable row level security"],
        [
            "alter table t1369 rename to p1369",
            flag.format("p1369"),
            "drop table p1369",
            "create table p1369 (a int)",
            flag.format("p1369"),
        ],
    )
    assert got == ["ALTER TABLE", [(True,)], "DROP TABLE", "CREATE TABLE", [(False,)]]
