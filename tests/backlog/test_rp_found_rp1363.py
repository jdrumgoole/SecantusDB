"""Tests of the divergences found while working RP-1363 (a `public.`-qualified
missing relation lost its schema in the 42P01; fixed).

Fixed with it, each a relation `qualify` did not reach, so it was read by its
bare name: a MERGE's target (RP-1660); the table of a `DROP TRIGGER`, `DROP
RULE` or `DROP POLICY` (RP-1661); and a TABLESAMPLE's, a LIKE's and a
CLUSTER's (RP-1662). Also a position sent for a relation found by name, or
one at the name rather than its schema (RP-1663).

Open: MERGE's three-part references (RP-1664), the notices of `ALTER ... IF
EXISTS` (RP-1665) and `DROP ... IF EXISTS` (RP-1666), missing relations that
are accepted (RP-1667), `pg_catalog.` names (RP-1669). Relations of another
kind (RP-1668) are fixed. Positions (RP-1670) are fixed.

Each statement runs in a transaction that is rolled back, after the module's
setup. The expected answers were measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

SETUP = (
    "create schema s1363",
    "create table public.w1363 (id int primary key, x int)",
    "create table s1363.w1363 (id int primary key, x int, y int)",
    "insert into public.w1363 values (1, 1)",
    "insert into s1363.w1363 values (2, 2, 2)",
    "create function public.f1363() returns trigger language plpgsql as"
    " $$ begin return new; end $$",
    "create view public.v1363 as select 1 as x",
    "create sequence public.sq1363",
    "create index ix1363 on public.w1363 (x)",
    "create type public.c1363 as (a int)",
    "create table public.e1363 (id int)",
)

OBJECTS = tuple(
    statement.format(t=t)
    for t in ("public.w1363", "s1363.w1363")
    for statement in (
        "create trigger g1363 before insert on {t} for each row execute function public.f1363()",
        "create rule r1363 as on update to {t} where false do instead nothing",
        "create policy p1363 on {t}",
    )
)


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def answer(dsn: str, *statements: str, notices: bool = False) -> Any:
    """The last statement's answer, after `SETUP` and the others, all rolled
    back: `(sqlstate, message, position)` for an error, its rows, or its
    command tag. With `notices`, that and the messages it sent."""
    sent: list[str] = []
    with psycopg.connect(dsn) as c:
        try:
            for s in (*SETUP, *statements[:-1]):
                c.execute(s)
            c.add_notice_handler(lambda d: sent.append(d.message_primary or ""))
            got: Any
            try:
                cur = c.execute(statements[-1])
                got = cur.fetchall() if cur.description else cur.statusmessage
            except psycopg.Error as e:
                got = (e.sqlstate, e.diag.message_primary, e.diag.statement_position)
            return (got, sent) if notices else got
        finally:
            c.rollback()


MERGE = (
    "merge into {} using (values (1), (2)) q (a) on w1363.id = q.a"
    " when matched then update set x = 99"
    " when not matched then insert (id, x) values (q.a, 50)"
)
ROWS = (
    "select 'public', id, x from public.w1363 union all"
    " select 's1363', id, x from s1363.w1363 order by 1, 2"
)
IN_PUBLIC = [("public", 1, 99), ("public", 2, 50), ("s1363", 2, 2)]
IN_S = [("public", 1, 1), ("s1363", 1, 50), ("s1363", 2, 99)]
MERGED = {
    ("s1363.w1363", "public"): IN_S,
    ("public.w1363", "public"): IN_PUBLIC,
    ("w1363", "public"): IN_PUBLIC,
    ("w1363", "s1363, public"): IN_S,
    ("public.w1363", "s1363"): IN_PUBLIC,
    ("s1363.w1363", "pg_catalog"): IN_S,
}


@pytest.mark.backlog_fixed("RP-1660")
@pytest.mark.parametrize("target,path", list(MERGED))
def test_merge_writes_the_target_it_names(dsn: str, target: str, path: str) -> None:
    """`merge into s.w` wrote `public.w`, and `merge into public.w` with `s`
    first on the path wrote `s.w`."""
    got = answer(dsn, f"set local search_path = {path}", MERGE.format(target), ROWS)
    assert got == MERGED[target, path]


MERGE_ERRORS = {
    "merge into s1363.w1363 using (values (1)) q (a) on w1363.id = q.a"
    " when matched then update set zz = 1": (
        "42703",
        'column "zz" of relation "w1363" does not exist',
        "96",
    ),
    "merge into s1363.nosuch n using public.w1363 q on true when matched then delete": (
        "42P01",
        'relation "s1363.nosuch" does not exist',
        "12",
    ),
}


@pytest.mark.backlog_fixed("RP-1660")
@pytest.mark.parametrize("query", list(MERGE_ERRORS))
def test_merge_error_names_the_target(dsn: str, query: str) -> None:
    """A missing target lost its schema, and a missing SET column's message
    was nested in another."""
    assert answer(dsn, query) == MERGE_ERRORS[query]


LEFT = {
    "trigger g1363": "select n.nspname from pg_trigger t join pg_class c on c.oid = t.tgrelid"
    " join pg_namespace n on n.oid = c.relnamespace where t.tgname = 'g1363'",
    "rule r1363": "select schemaname from pg_rules where rulename = 'r1363'",
    "policy p1363": "select schemaname from pg_policies where policyname = 'p1363'",
}
DROPPED = {
    ("s1363.w1363", "public"): "public",
    ("public.w1363", "s1363"): "s1363",
    ("w1363", "public"): "s1363",
    ("w1363", "s1363, public"): "public",
}


@pytest.mark.backlog_fixed("RP-1661")
@pytest.mark.parametrize("what", list(LEFT))
@pytest.mark.parametrize("table,path", list(DROPPED))
def test_drop_finds_the_object_on_the_table_it_names(
    dsn: str, what: str, table: str, path: str
) -> None:
    """`drop policy p on s.w` dropped `public.w`'s policy."""
    got = answer(
        dsn, *OBJECTS, f"set local search_path = {path}", f"drop {what} on {table}", LEFT[what]
    )
    assert got == [(DROPPED[table, path],)]


@pytest.mark.backlog_fixed("RP-1661")
@pytest.mark.parametrize("what", list(LEFT))
def test_drop_on_a_table_not_found(dsn: str, what: str) -> None:
    """A table off the path, missing, or in a missing schema; with IF EXISTS
    each is skipped, with PostgreSQL's notice."""
    kind = what.split()[0]
    tag = f"DROP {kind.upper()}"
    for path, table, code, message in (
        ("pg_catalog", "w1363", "42P01", 'relation "w1363" does not exist'),
        ("public", "nosuch", "42P01", 'relation "nosuch" does not exist'),
        ("public", "public.nosuch", "42P01", 'relation "public.nosuch" does not exist'),
        ("public", "s1363.nosuch", "42P01", 'relation "s1363.nosuch" does not exist'),
        ("public", "nosch.w1363", "3F000", 'schema "nosch" does not exist'),
    ):
        setup = (*OBJECTS, f"set local search_path = {path}")
        assert answer(dsn, *setup, f"drop {what} on {table}") == (code, message, None)
        got = answer(dsn, *setup, f"drop {kind} if exists p1363 on {table}", notices=True)
        assert got == (tag, [f"{message}, skipping"])


@pytest.mark.backlog_fixed("RP-1661")
def test_alter_trigger_finds_its_table_first(dsn: str) -> None:
    """`alter trigger` on a missing table was the trigger's 42704."""
    got = answer(dsn, "alter trigger g1363 on s1363.nosuch rename to h1363")
    assert got == ("42P01", 'relation "s1363.nosuch" does not exist', None)


WALK_MISSED = {
    ("select id from s1363.w1363 tablesample system (100)",): [(2,)],
    (
        "create table t1363 (like s1363.w1363)",
        "select attname from pg_attribute where attrelid = 't1363'::regclass"
        " and attnum > 0 order by attnum",
    ): [("id",), ("x",), ("y",)],
    (
        "cluster s1363.w1363 using w1363_pkey",
        "select n.nspname from pg_index i join pg_class c on c.oid = i.indrelid"
        " join pg_namespace n on n.oid = c.relnamespace where i.indisclustered",
    ): [("s1363",)],
}


@pytest.mark.backlog_fixed("RP-1662")
@pytest.mark.parametrize("statements", list(WALK_MISSED), ids=lambda s: s[0])
def test_schema_of_a_relation_the_walk_missed(dsn: str, statements: tuple[str, ...]) -> None:
    """Each read, copied or clustered `public`'s table of the name."""
    assert answer(dsn, *statements) == WALK_MISSED[statements]


# The 42P01's position: none where the relation is found by name
# (`RangeVarGetRelid`), else where its name starts, the schema included.
POSITIONS = {
    "truncate {}": None,
    "lock table {}": None,
    "create index on {} (x)": None,
    "create table t1363 () inherits ({})": None,
    "create table t1363 partition of {} for values in (1)": None,
    "create table t1363 (a int references {})": None,
    "create table t1363 (like {})": "26",
    "create trigger g before insert on {} for each row execute function public.f1363()": None,
    "create policy p on {}": None,
    "alter policy p on {} using (true)": None,
    "create statistics st1363 on a, b from {}": None,
    "create publication pb1363 for table {}": None,
    "refresh materialized view {}": None,
    "comment on table {} is 'x'": None,
    "comment on column {}.a is 'x'": None,
    "comment on index {} is 'x'": None,
    "comment on constraint c on {} is 'x'": None,
    "grant select on {} to public": None,
    "revoke select on {} from public": None,
    "reindex table {}": None,
    "analyze {}": None,
    "cluster {}": None,
    "alter index {} set (fillfactor = 50)": None,
    "prepare p1363 as select * from {}": "32",
    "with nosuch as (select 1) select * from {}": "41",
    "select * from {} tablesample system (10)": "15",
    "merge into public.w1363 using {} n on true when matched then delete": "31",
}


@pytest.mark.backlog_fixed("RP-1663")
@pytest.mark.parametrize("name", ["public.nosuch", "s1363.nosuch"])
@pytest.mark.parametrize("query", list(POSITIONS))
def test_relation_found_by_name_has_no_position(dsn: str, query: str, name: str) -> None:
    """Utility statements sent a position, and a qualified name's was at its
    last part."""
    got = answer(dsn, query.format(name))
    assert got == ("42P01", f'relation "{name}" does not exist', POSITIONS[query])


# A literal read as a `regclass` is looked up as its expression is analysed,
# so it has a position.
IN_A_LITERAL = {
    "create table t1363 (a int default nextval('nosuch'))": "43",
    "create table t1363 (a int check (a > 'nosuch'::regclass::oid::int))": "38",
    "create index on public.w1363 (id) where id > 'nosuch'::regclass::oid::int": "46",
}


@pytest.mark.backlog_fixed("RP-1663")
@pytest.mark.parametrize("query", list(IN_A_LITERAL))
def test_relation_in_a_literal_keeps_its_position(dsn: str, query: str) -> None:
    """Only a relation the statement itself opens has no position."""
    got = answer(dsn, query)
    assert got == ("42P01", 'relation "nosuch" does not exist', IN_A_LITERAL[query])


@pytest.mark.backlog_fixed("RP-1663")
def test_keyword_relation_name_position(dsn: str) -> None:
    """A keyword after the dot is a name too: this was at 22."""
    got = answer(dsn, "select * from public.tables")
    assert got == ("42P01", 'relation "public.tables" does not exist', "15")


SELF = [
    "create table public.n1363 (id int primary key, p int references public.n1363)",
    "create table n1363 (id int primary key, p int references public.n1363)",
    "create table public.n1363 (id int primary key, p int,"
    " foreign key (p) references public.n1363 (id))",
]


@pytest.mark.backlog_fixed("RP-1363")
@pytest.mark.parametrize("create", SELF)
def test_public_qualified_self_reference(dsn: str, create: str) -> None:
    """The table a CREATE makes is not a missing one."""
    got = answer(dsn, create, "insert into public.n1363 values (1, 1)")
    assert got == "INSERT 0 1"


@pytest.mark.backlog_fixed("RP-1363")
def test_relation_made_in_the_same_block_is_found(dsn: str) -> None:
    """One made earlier in the same PL/pgSQL block is not missing either."""
    body = (
        "do $$ begin create table public.n1363 (a int);"
        " insert into public.n1363 values (1);"
        " create view public.m1363 as select * from public.n1363;"
        " perform * from public.m1363; create sequence public.o1363;"
        " alter sequence public.o1363 restart; end $$"
    )
    assert answer(dsn, body) == "DO"


THREE_PART = [
    "merge into public.w1363 using (values (1)) q (a) on public.w1363.id = q.a"
    " when matched then delete",
    "merge into s1363.w1363 using (values (2)) q (a) on s1363.w1363.id = q.a"
    " when matched then delete",
]


@pytest.mark.backlog_fixed("RP-1664")
@pytest.mark.parametrize("query", THREE_PART)
def test_merge_three_part_reference(dsn: str, query: str) -> None:
    """`schema.table.column` named the unaliased target."""
    assert answer(dsn, query) == "MERGE 1"


@pytest.mark.backlog_fixed("RP-1664")
def test_merge_three_part_reference_in_not_matched_insert(dsn: str) -> None:
    """A WHEN NOT MATCHED action cannot see the target (PostgreSQL 15.20)."""
    q = (
        "merge into public.w1363 using (values (1)) q (a) on public.w1363.id = q.a"
        " when not matched then insert (id) values (public.w1363.id)"
    )
    msg = 'invalid reference to FROM-clause entry for table "w1363"'
    assert answer(dsn, q)[:2] == ("42P01", msg)


ALTER_IF_EXISTS = {
    "alter table if exists s1363.nosuch add column y int": "ALTER TABLE",
    "alter table if exists public.nosuch rename to zz": "ALTER TABLE",
    "alter table if exists nosuch rename column a to b": "ALTER TABLE",
    "alter sequence if exists s1363.nosuch restart": "ALTER SEQUENCE",
    "alter foreign table if exists nosuch add column y int": "ALTER FOREIGN TABLE",
    "alter foreign table if exists s1363.nosuch rename to zz": "ALTER FOREIGN TABLE",
}


@pytest.mark.backlog_fixed("RP-1665")
@pytest.mark.parametrize("query", list(ALTER_IF_EXISTS))
def test_alter_if_exists_notice(dsn: str, query: str) -> None:
    """The notice named the relation without its schema; nothing was sent."""
    notice = 'relation "nosuch" does not exist, skipping'
    assert answer(dsn, query, notices=True) == (ALTER_IF_EXISTS[query], [notice])


@pytest.mark.backlog_fixed("RP-1666")
@pytest.mark.parametrize("kind", ["trigger", "rule", "policy"])
def test_drop_if_exists_notice_names_the_table_as_written(dsn: str, kind: str) -> None:
    """The notice named the table as the statement wrote it."""
    got = answer(dsn, f"drop {kind} if exists zz on s1363.w1363", notices=True)
    notice = f'{kind} "zz" for relation "s1363.w1363" does not exist, skipping'
    assert got == (f"DROP {kind.upper()}", [notice])


@pytest.mark.backlog_fixed("RP-1666")
@pytest.mark.parametrize("kind", ["trigger", "rule", "policy"])
def test_drop_if_exists_missing_relation_notice_as_written(dsn: str, kind: str) -> None:
    """A missing table is named as written too (`owningrel_does_not_exist_skipping`)."""
    got = answer(dsn, f"drop {kind} if exists zz on pg_catalog.nosuch", notices=True)
    notice = 'relation "pg_catalog.nosuch" does not exist, skipping'
    assert got == (f"DROP {kind.upper()}", [notice])


ACCEPTED = {
    "alter sequence public.sq1363 owned by nosuch.a": None,
    "grant usage on sequence nosuch to public": None,
    "comment on trigger g on nosuch is 'x'": None,
    "create policy p on public.w1363 using (exists (select 1 from nosuch))": None,
    "create policy p on public.w1363 using (id > 'nosuch'::regclass::oid::int)": None,
    # Over no rows: the key is evaluated, and refused, over some.
    "create index on public.e1363 ((id + 'nosuch'::regclass::oid::int))": "37",
    "create statistics st1363 on (id + 'nosuch'::regclass::oid::int), x from public.w1363": "35",
}


@pytest.mark.backlog_fixed("RP-1667")
@pytest.mark.parametrize("query", ACCEPTED)
def test_missing_relation_refused(dsn: str, query: str) -> None:
    """Each answered its command tag; now it looks the relation up when the
    statement runs."""
    got = answer(dsn, query)
    assert got == ("42P01", 'relation "nosuch" does not exist', ACCEPTED[query])


MISSING = "42P01", 'relation "nosuch" does not exist'
LOOKED_UP: dict[str, tuple[str, str, str | None]] = {
    # `regclassin` at analysis: at the literal.
    "create trigger g1367 before insert on public.w1363 for each row"
    " when (new.id > 'nosuch'::regclass::oid::int) execute function public.f1363()": (
        *MISSING,
        "80",
    ),
    "create publication pb1367 for table public.w1363 where (id > 'nosuch'::regclass::oid::int)": (
        *MISSING,
        "62",
    ),
    # `process_owned_by`, `objectNamesToOids`, `get_object_address`: by
    # name outside parse analysis, so no position.
    "create sequence sq1367 owned by nosuch.a": (*MISSING, None),
    "alter sequence public.sq1363 owned by public.w1363.nocol": (
        "42703",
        'column "nocol" of relation "w1363" does not exist',
        None,
    ),
    "grant usage on sequence public.w1363 to public": (
        "42809",
        '"w1363" is not a sequence',
        None,
    ),
    "comment on trigger nosuch on public.w1363 is 'x'": (
        "42704",
        'trigger "nosuch" for table "w1363" does not exist',
        None,
    ),
    # A policy's expression, transformed with no query text.
    "create policy p on public.w1363 using (nocol > 1)": (
        "42703",
        'column "nocol" does not exist',
        None,
    ),
    "create policy p on public.w1363 using (id > 0) with check (exists (select 1 from nosuch))": (
        *MISSING,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1667")
@pytest.mark.parametrize("query", LOOKED_UP)
def test_name_looked_up_when_the_statement_runs(dsn: str, query: str) -> None:
    """The same lookups' other paths, and their positions (PostgreSQL
    15.20)."""
    assert answer(dsn, query) == LOOKED_UP[query]


@pytest.mark.backlog_fixed("RP-1667")
def test_alter_policy_expression_analysed(dsn: str) -> None:
    """ALTER POLICY's new USING is analysed as CREATE POLICY's is."""
    got = answer(
        dsn,
        "create policy p1363 on public.w1363",
        "alter policy p1363 on public.w1363 using (id in (select id from nosuch))",
    )
    assert got == (*MISSING, None)


@pytest.mark.backlog_fixed("RP-1667")
def test_copy_where_regclass_refused(dsn: str) -> None:
    """COPY FROM's WHERE is analysed before any row is read."""
    with psycopg.connect(dsn) as c:
        try:
            for st in SETUP:
                c.execute(st)
            copy = "copy public.w1363 from stdin where id > 'nosuch'::regclass::oid::int"
            with (
                pytest.raises(psycopg.errors.UndefinedTable) as ei,
                c.cursor().copy(copy) as cp,
            ):
                cp.write("5\t5\n")
            assert ei.value.diag.statement_position == "41"
        finally:
            c.rollback()


OTHER_KINDS: dict[str, Any] = {
    "lock table v1363": "LOCK TABLE",
    "create table t1363 (like v1363)": "CREATE TABLE",
    "create table t1363 (like c1363)": "CREATE TABLE",
    "comment on column v1363.x is 'x'": "COMMENT",
    "alter table ix1363 rename to iy1363": "ALTER TABLE",
    "select * from ix1363": ("42809", '"ix1363" is an index', "15"),
    "lock table ix1363": ("42809", 'cannot lock relation "ix1363"', None),
    "comment on column ix1363.x is 'x'": (
        "42809",
        'cannot set comment on relation "ix1363"',
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1668")
@pytest.mark.parametrize("query", list(OTHER_KINDS))
def test_relation_of_another_kind(dsn: str, query: str) -> None:
    """A view or an index was not found as the relation it is (42P01); now
    each is found by its name, as in `pg_class`, and refused by its kind."""
    assert answer(dsn, query) == OTHER_KINDS[query]


@pytest.mark.backlog_fixed("RP-1668")
def test_relation_of_another_kind_reads_back(dsn: str) -> None:
    """A view column's comment is `pg_description`'s, under the column's
    attnum; a LIKE of a view copies its columns; an index made in the same
    transaction is refused by its kind (PostgreSQL 15.20)."""
    got = answer(
        dsn,
        "comment on column v1363.x is 'vx'",
        "select col_description('v1363'::regclass, 1)",
    )
    assert got == [("vx",)]
    got = answer(
        dsn,
        "create table t1363 (like v1363)",
        "select attname, atttypid::regtype::text from pg_attribute"
        " where attrelid = 't1363'::regclass and attnum > 0",
    )
    assert got == [("x", "integer")]
    got = answer(dsn, "create index ix1363b on public.e1363 (id)", "select * from ix1363b")
    assert got == ("42809", '"ix1363b" is an index', "15")


@pytest.mark.backlog_fixed("RP-1669")
def test_pg_catalog_qualified_missing_relation(dsn: str) -> None:
    """The name was reported as written, where it starts."""
    got = answer(dsn, "select * from pg_catalog.nosuch")
    assert got == ("42P01", 'relation "pg_catalog.nosuch" does not exist', "15")


MENTIONS = {
    "create table nosuch as select * from nosuch": (
        "42P01",
        'relation "nosuch" does not exist',
        "38",
    ),
    "create table t1363 (a int references nosuch, b int default nextval('nosuch'))": (
        "42P01",
        'relation "nosuch" does not exist',
        "68",
    ),
    "select * from public.c1363": ("42809", '"c1363" is a composite type', "15"),
}


@pytest.mark.backlog_fixed("RP-1670")
@pytest.mark.parametrize("query", list(MENTIONS))
def test_relation_error_position(dsn: str, query: str) -> None:
    """Was at the first mention of the name (a CTAS's target, a REFERENCES
    looked up after the default's literal, a schema-qualified composite's
    name); now at the `RangeVar` that was being opened."""
    assert answer(dsn, query) == MENTIONS[query]


@pytest.mark.backlog_fixed("RP-1670")
def test_relation_error_position_in_plpgsql(dsn: str) -> None:
    """A PL/pgSQL statement's missing relation had no position; it is the
    statement's internal query, at its `RangeVar` (PostgreSQL 15.20)."""
    with psycopg.connect(dsn) as c, pytest.raises(psycopg.errors.UndefinedTable) as ei:
        c.execute("do $$ begin insert into nosuch values (1); end $$")
    d = ei.value.diag
    assert (d.internal_query, d.internal_position, d.statement_position) == (
        "insert into nosuch values (1)",
        "13",
        None,
    )
    assert d.context == "PL/pgSQL function inline_code_block line 1 at SQL statement"
