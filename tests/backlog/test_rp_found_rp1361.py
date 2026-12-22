"""Regression tests of RP-1361 (a rule action's missing relation or column
was accepted, and its rule stored; each is refused at the name), and of what
was found while working it. Fixed with it: a materialized view over a
temporary table was made (RP-1639); a rule action on an index, a composite
type or a sequence's whole row was accepted (RP-1640); a rule action's
assignment of the wrong type had no position (RP-1641); a forward reference
to a WITH item had no DETAIL (RP-1642); and a recursive query's analysis
error was raised in an aborted block (RP-1643). Then RP-1644: a rule
action's missing function, type or operator was accepted. Open: RP-1646
and RP-1649.

An answer is `(sqlstate, message, position, detail, hint)` for an error, or
the last command tag. Each statement runs in a transaction that is rolled
back, after `SETUP`. The expected answers were measured on a private
PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

SETUP = (
    "create table t1361 (x int, y text)",
    "create table u1361 (k int primary key, dd int, name text)",
    "create schema s1361",
    "create table s1361.w1361 (a int, b int)",
    "create view v1361 as select k, name from u1361",
    "create sequence q1361",
    "create type c1361 as (f1 int, f2 text)",
    "create temp table tt1361 (p int, q int)",
)


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def answer(dsn: str, query: str, setup: tuple[str, ...] = SETUP) -> Any:
    """`query`'s answer after `setup`, all rolled back."""
    with psycopg.connect(dsn) as c:
        try:
            for s in setup:
                c.execute(s)
            try:
                cur = c.execute(query)
                while cur.nextset():
                    pass
            except psycopg.Error as e:
                d = e.diag
                return (
                    e.sqlstate,
                    d.message_primary,
                    d.statement_position,
                    d.message_detail,
                    d.message_hint,
                )
            return cur.statusmessage
        finally:
            c.rollback()


# `parserOpenTable`, `isFutureCTE` and `regclassin`.
RELATIONS = {
    (
        "create rule r1361 as on insert to t1361 do instead insert into"
        " public.nosuch1361 values (1)"
    ): ("42P01", 'relation "public.nosuch1361" does not exist', "64", None, None),
    (
        "create rule r1361 as on insert to t1361 do instead insert into"
        " nosch1361.nosuch1361 values (1)"
    ): ("42P01", 'relation "nosch1361.nosuch1361" does not exist', "64", None, None),
    ("create rule r1361 as on insert to t1361 do instead insert into w1361 values (1)"): (
        "42P01",
        'relation "w1361" does not exist',
        "64",
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 do instead update nosuch1361 set k = 1": (
        "42P01",
        'relation "nosuch1361" does not exist',
        "59",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead delete from u1361 using nosuch1361"): (
        "42P01",
        'relation "nosuch1361" does not exist',
        "76",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead select * from pg_temp.nosuch1361"): (
        "42P01",
        'relation "pg_temp.nosuch1361" does not exist',
        "66",
        None,
        None,
    ),
    (
        "create rule r1361 as on insert to t1361 do instead (insert into u1361"
        " (k) values (1); insert into nosuch1361 values (1))"
    ): ("42P01", 'relation "nosuch1361" does not exist', "99", None, None),
    (
        "create rule r1361 as on insert to t1361 do instead with a as (select *"
        " from b), b as (select 1) select * from a"
    ): (
        "42P01",
        'relation "b" does not exist',
        "77",
        (
            'There is a WITH item named "b", but it cannot be referenced from this'
            " part of the query."
        ),
        "Use WITH RECURSIVE, or re-order the WITH items to remove forward references.",
    ),
    ("create rule r1361 as on insert to t1361 do instead select 1 from otherdb.public.u1361"): (
        "0A000",
        'cross-database references are not implemented: "otherdb.public.u1361"',
        "66",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead select 'nosuch1361'::regclass"): (
        "42P01",
        'relation "nosuch1361" does not exist',
        "59",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead select 'nosch1361.x'::regclass"): (
        "3F000",
        'schema "nosch1361" does not exist',
        "59",
        None,
        None,
    ),
    (
        "create rule r1361 as on insert to t1361 where exists (select 1 from"
        " nosuch1361) do instead nothing"
    ): ("42P01", 'relation "nosuch1361" does not exist', "69", None, None),
    ("create rule r1361 as on insert to v1361 do instead insert into nosuch1361 values (1)"): (
        "42P01",
        'relation "nosuch1361" does not exist',
        "64",
        None,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1361")
@pytest.mark.parametrize("query", list(RELATIONS))
def test_missing_relation_refused(dsn: str, query: str) -> None:
    """Each was accepted, or its rule stored with no trees."""
    assert answer(dsn, query) == RELATIONS[query]


# `errorMissingColumn`, `checkInsertTargets`, `transformUpdateTargetList`,
# `unknown_attribute`, and an ambiguous or repeated column.
COLUMNS = {
    ("create rule r1361 as on insert to t1361 do instead insert into u1361 (nosuch) values (1)"): (
        "42703",
        'column "nosuch" of relation "u1361" does not exist',
        "71",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead insert into u1361 values (new.nosuch)"): (
        "42703",
        "column new.nosuch does not exist",
        "78",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead insert into u1361 values (new.xx)"): (
        "42703",
        "column new.xx does not exist",
        "78",
        None,
        'Perhaps you meant to reference the column "new.x".',
    ),
    ("create rule r1361 as on insert to t1361 do instead insert into u1361 values (x)"): (
        "42703",
        'column "x" does not exist',
        "78",
        None,
        (
            'There is a column named "x" in table "old", but it cannot be referenced'
            " from this part of the query."
        ),
    ),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " select aa from s1361.w1361"
    ): (
        "42703",
        'column "aa" does not exist',
        "81",
        None,
        'Perhaps you meant to reference the column "w1361.a".',
    ),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " select s1361.w1361.nosuch from s1361.w1361"
    ): ("42703", "column w1361.nosuch does not exist", "81", None, None),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " values (1) on conflict (k) do update set nosuch = 1"
    ): ("42703", 'column "nosuch" of relation "u1361" does not exist', "115", None, None),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " values (1) on conflict (k) do update set name = excluded.nosuch"
    ): ("42703", "column excluded.nosuch does not exist", "122", None, None),
    "create rule r1361 as on insert to t1361 do instead update u1361 set nosuch = 1": (
        "42703",
        'column "nosuch" of relation "u1361" does not exist',
        "69",
        None,
        None,
    ),
    (
        "create rule r1361 as on insert to t1361 do instead update u1361 set k = 1 where nosuch = 1"
    ): ("42703", 'column "nosuch" does not exist', "81", None, None),
    ("create rule r1361 as on insert to t1361 do instead insert into tt1361 (nosuch) values (1)"): (
        "42703",
        'column "nosuch" of relation "tt1361" does not exist',
        "72",
        None,
        None,
    ),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " values (1) returning nosuch"
    ): ("42703", 'column "nosuch" does not exist', "95", None, None),
    (
        "create rule r1361 as on insert to t1361 do instead select k from u1361"
        " join s1361.w1361 using (k)"
    ): (
        "42703",
        'column "k" specified in USING clause does not exist in right table',
        None,
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 do instead select (row(1, 2)).nosuch": (
        "42703",
        'could not identify column "nosuch" in record data type',
        "60",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead select (dd).nosuch from u1361"): (
        "42809",
        "column notation .nosuch applied to type integer, which is not a composite type",
        "60",
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 do instead select k from u1361, v1361": (
        "42702",
        'column reference "k" is ambiguous',
        "59",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead insert into u1361 (k, k) values (1, 2)"): (
        "42701",
        'column "k" specified more than once',
        "74",
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 do instead select *": (
        "42601",
        "SELECT * with no tables specified is not valid",
        "59",
        None,
        None,
    ),
    "create rule r1361 as on update to t1361 do instead select y from u1361": (
        "42703",
        'column "y" does not exist',
        "59",
        None,
        (
            'There is a column named "y" in table "old", but it cannot be referenced'
            " from this part of the query."
        ),
    ),
    "create rule r1361 as on update to t1361 where x > 1 do instead nothing": (
        "42702",
        'column reference "x" is ambiguous',
        "47",
        None,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1361")
@pytest.mark.parametrize("query", list(COLUMNS))
def test_missing_column_refused(dsn: str, query: str) -> None:
    """Each was accepted."""
    assert answer(dsn, query) == COLUMNS[query]


# `errorMissingRTE`, `check_lateral_ref_ok`, `checkNameSpaceConflicts` and a
# window no WINDOW clause defines.
ENTRIES = {
    ("create rule r1361 as on insert to t1361 do instead insert into u1361 values (neww.x)"): (
        "42P01",
        'missing FROM-clause entry for table "neww"',
        "78",
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 do instead select zz.* from u1361": (
        "42P01",
        'missing FROM-clause entry for table "zz"',
        "59",
        None,
        None,
    ),
    (
        "create rule r1361 as on insert to t1361 do instead update u1361 z set k"
        " = 1 where u1361.k = 1"
    ): (
        "42P01",
        'invalid reference to FROM-clause entry for table "u1361"',
        "83",
        None,
        'Perhaps you meant to reference the table alias "z".',
    ),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " select q.k from u1361, (select u1361.k) q"
    ): (
        "42P01",
        'invalid reference to FROM-clause entry for table "u1361"',
        "105",
        None,
        (
            'There is an entry for table "u1361", but it cannot be referenced from'
            " this part of the query."
        ),
    ),
    "create rule r1361 as on insert to t1361 do instead select cc.f1 from u1361": (
        "42P01",
        'missing FROM-clause entry for table "cc"',
        "59",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead select u1361.k from u1361, u1361"): (
        "42712",
        'table name "u1361" specified more than once',
        None,
        None,
        None,
    ),
    (
        "create rule r1361 as on insert to t1361 do instead update u1361 set k ="
        " 1 from lateral (select u1361.k) z"
    ): (
        "42P10",
        'invalid reference to FROM-clause entry for table "u1361"',
        "96",
        None,
        (
            'There is an entry for table "u1361", but it cannot be referenced from'
            " this part of the query."
        ),
    ),
    (
        "create rule r1361 as on insert to t1361 do instead select z.k from u1361"
        " right join lateral (select u1361.k) z on true"
    ): (
        "42P10",
        'invalid reference to FROM-clause entry for table "u1361"',
        "101",
        "The combining JOIN type must be INNER or LEFT for a LATERAL reference.",
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead select sum(k) over nosuch from u1361"): (
        "42704",
        'window "nosuch" does not exist',
        "71",
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 where old.x > 1 do instead nothing": (
        "42P01",
        'invalid reference to FROM-clause entry for table "old"',
        "47",
        None,
        (
            'There is an entry for table "old", but it cannot be referenced from this'
            " part of the query."
        ),
    ),
}


@pytest.mark.backlog_fixed("RP-1361")
@pytest.mark.parametrize("query", list(ENTRIES))
def test_missing_from_entry_refused(dsn: str, query: str) -> None:
    """Each was accepted."""
    assert answer(dsn, query) == ENTRIES[query]


# What exists is still found: the temporary namespace (searched first for a
# relation), the catalogs, system columns and functions' columns.
ACCEPTED = {
    (
        "create rule r1361 as on insert to t1361 do instead insert into tt1361 values (new.x, 1)"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead insert into pg_temp.tt1361 values (1)"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " select p from tt1361"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " select last_value from q1361"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select ctid, xmin, tableoid from u1361"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select relnatts from pg_class"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select table_name"
        " from information_schema.tables"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select pid from pg_stat_activity"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select key, value from json_each('{}')"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select a, b from"
        " json_to_record('{}') as x(a int, b text)"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select ordinality,"
        " unnest from unnest(array[1]) with ordinality"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select"
        " 'u1361_pkey'::regclass, '-'::regclass, 'tt1361'::regclass"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select public.u1361.k from u1361"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select pg_temp.tt1361.p from tt1361"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select (u1361).name, u1361 from u1361"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead select l.a from"
        " u1361, lateral (select a from s1361.w1361 where a = k) l"
    ): "CREATE RULE",
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " values (new.x) on conflict (k) do update set name = excluded.name"
    ): "CREATE RULE",
    (
        "create schema s1361b create table a1361 (x int) create view b1361 as select x from a1361"
    ): "CREATE SCHEMA",
    (
        "set local search_path = pg_temp, s1361; create rule r1361 as on insert"
        " to public.t1361 do also select a, p from w1361, tt1361"
    ): "CREATE RULE",
}


@pytest.mark.backlog_fixed("RP-1361")
@pytest.mark.parametrize("query", list(ACCEPTED))
def test_existing_names_still_accepted(dsn: str, query: str) -> None:
    """No existing name is refused as missing."""
    assert answer(dsn, query) == ACCEPTED[query]


@pytest.mark.backlog_fixed("RP-1361")
def test_rule_on_a_temporary_table_has_trees_and_runs(dsn: str) -> None:
    """The analysis did not look in the temporary namespace, so the rule's
    `pg_rewrite` row had no trees."""
    with psycopg.connect(dsn) as c:
        try:
            for s in SETUP:
                c.execute(s)
            c.execute(
                "create rule r1361 as on insert to t1361 do also insert into tt1361 values (new.x)"
            )
            c.execute("insert into t1361 values (5)")
            rows = c.execute("select p from tt1361").fetchall()
            trees = c.execute(
                "select ev_action is not null from pg_rewrite where rulename = 'r1361'"
            ).fetchall()
        finally:
            c.rollback()
    assert (rows, trees) == ([(5,)], [(True,)])


# `isQueryUsingTempRelation`.
TEMP_MATVIEW = {
    "create materialized view m1361 as select p from tt1361": (
        "0A000",
        "materialized views must not use temporary tables or views",
        None,
        None,
        None,
    ),
    ("create materialized view m1361 as select k from u1361 where exists (select 1 from tt1361)"): (
        "0A000",
        "materialized views must not use temporary tables or views",
        None,
        None,
        None,
    ),
    ("create materialized view m1361 as with q as (select 1 from tt1361) select 1 as one"): (
        "0A000",
        "materialized views must not use temporary tables or views",
        None,
        None,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1639")
@pytest.mark.parametrize("query", list(TEMP_MATVIEW))
def test_materialized_view_over_temp_table_refused(dsn: str, query: str) -> None:
    """Each made the materialized view."""
    assert answer(dsn, query) == TEMP_MATVIEW[query]


# `table_open` and `makeWholeRowVar`.
WRONG_KIND = {
    ("create rule r1361 as on insert to t1361 do instead insert into u1361_pkey values (1)"): (
        "42809",
        '"u1361_pkey" is an index',
        "64",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead insert into c1361 values (1)"): (
        "42809",
        '"c1361" is a composite type',
        "64",
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 do instead select * from u1361_pkey": (
        "42809",
        '"u1361_pkey" is an index',
        "66",
        None,
        None,
    ),
    ("create rule r1361 as on insert to t1361 do instead select q1361.nosuch from q1361"): (
        "42809",
        'relation "q1361" does not have a composite type',
        None,
        None,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1640")
@pytest.mark.parametrize("query", list(WRONG_KIND))
def test_relation_of_the_wrong_kind_refused(dsn: str, query: str) -> None:
    """Each was accepted."""
    assert answer(dsn, query) == WRONG_KIND[query]


# `transformAssignedExpr` points at the expression.
ASSIGNED = {
    ("create rule r1361 as on insert to t1361 do instead insert into u1361 values (new)"): (
        "42804",
        'column "k" is of type integer but expression is of type t1361',
        "78",
        None,
        "You will need to rewrite or cast the expression.",
    ),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " values ('x'::text)"
    ): (
        "42804",
        'column "k" is of type integer but expression is of type text',
        "82",
        None,
        "You will need to rewrite or cast the expression.",
    ),
    (
        "create rule r1361 as on insert to t1361 do instead insert into u1361 (k)"
        " select name from u1361"
    ): (
        "42804",
        'column "k" is of type integer but expression is of type text',
        "81",
        None,
        "You will need to rewrite or cast the expression.",
    ),
    "create rule r1361 as on insert to t1361 do instead update u1361 set k = name": (
        "42804",
        'column "k" is of type integer but expression is of type text',
        "73",
        None,
        "You will need to rewrite or cast the expression.",
    ),
}


@pytest.mark.backlog_fixed("RP-1641")
@pytest.mark.parametrize("query", list(ASSIGNED))
def test_assignment_type_error_positioned(dsn: str, query: str) -> None:
    """Each 42804 had no position."""
    assert answer(dsn, query) == ASSIGNED[query]


# `parserOpenTable` on a WITH item not yet analysed.
FORWARD = {
    "with a as (select * from b), b as (select 1) select * from a": (
        "42P01",
        'relation "b" does not exist',
        "26",
        (
            'There is a WITH item named "b", but it cannot be referenced from this'
            " part of the query."
        ),
        "Use WITH RECURSIVE, or re-order the WITH items to remove forward references.",
    ),
    (
        "create materialized view m1361 as with a as (select * from b), b as"
        " (select 1) select * from a"
    ): (
        "42P01",
        'relation "b" does not exist',
        "60",
        (
            'There is a WITH item named "b", but it cannot be referenced from this'
            " part of the query."
        ),
        "Use WITH RECURSIVE, or re-order the WITH items to remove forward references.",
    ),
}


@pytest.mark.backlog_fixed("RP-1642")
@pytest.mark.parametrize("query", list(FORWARD))
def test_forward_with_reference_has_its_detail(dsn: str, query: str) -> None:
    """Each had the HINT but no DETAIL."""
    assert answer(dsn, query) == FORWARD[query]


@pytest.mark.backlog_fixed("RP-1643")
def test_recursive_query_in_an_aborted_block(dsn: str) -> None:
    """An aborted block analyses nothing: the recursive query was refused
    with its own 42804 rather than 25P02."""
    with psycopg.connect(dsn) as c:
        with pytest.raises(psycopg.errors.DivisionByZero):
            c.execute("select 1/0")
        try:
            c.execute(
                "with recursive r(n) as (select 1 union all select n + 1.5 from r) select * from r"
            )
            got = None
        except psycopg.Error as e:
            got = e.sqlstate
        c.rollback()
    assert got == "25P02"


# A recursive query is analysed before it is planned; its missing names keep
# their positions.
RECURSIVE = {
    (
        "with recursive r(n) as (select 1 union all select n + 1 from r where n <"
        " 3) select nosuch from r"
    ): ("42703", 'column "nosuch" does not exist', "84", None, None),
    (
        "with recursive r(n) as (select 1 union all select n + 1 from r where n <"
        " 3) select 'é', nosuch from r"
    ): ("42703", 'column "nosuch" does not exist', "89", None, None),
    (
        "  with recursive r(n) as (select 1 union all select n + 1 from r where n"
        " < 3) select * from r, nosuch1361"
    ): ("42P01", 'relation "nosuch1361" does not exist', "96", None, None),
}


@pytest.mark.backlog_fixed("RP-1361")
@pytest.mark.parametrize("query", list(RECURSIVE))
def test_recursive_query_missing_name_positioned(dsn: str, query: str) -> None:
    """Refused by the analysis, in the query as sent."""
    assert answer(dsn, query, ()) == RECURSIVE[query]


# `ParseFuncOrColumn`, `typenameType` and `op_error`.
OPEN_FUNC = {
    "create rule r1361 as on insert to t1361 do instead select nosuchfn(1)": (
        "42883",
        "function nosuchfn(integer) does not exist",
        "59",
        None,
        (
            "No function matches the given name and argument types. You might need to"
            " add explicit type casts."
        ),
    ),
    "create rule r1361 as on insert to t1361 do instead select 1::nosuchtype": (
        "42704",
        'type "nosuchtype" does not exist',
        "62",
        None,
        None,
    ),
    "create rule r1361 as on insert to t1361 do instead select 1 === 2": (
        "42883",
        "operator does not exist: integer === integer",
        "61",
        None,
        (
            "No operator matches the given name and argument types. You might need to"
            " add explicit type casts."
        ),
    ),
}


@pytest.mark.backlog_fixed("RP-1644")
@pytest.mark.parametrize("query", list(OPEN_FUNC))
def test_rule_action_missing_function_type_operator(dsn: str, query: str) -> None:
    """Each was accepted; it is refused at its name."""
    assert answer(dsn, query) == OPEN_FUNC[query]


# With the user's own function, operator and schema in the catalog. A user
# operator's `pg_operator.oprcode` was its function's name, so `::oid` on it
# failed and the analysis read no catalog at all; and a user function's
# `pronargdefaults` was 0, so a call leaving out a defaulted argument found
# no function. Measured on PostgreSQL 15.20.
USER_SETUP = (
    *SETUP,
    "create function f1644(x int) returns int language sql as 'select x + 1'",
    (
        "create function s1361.g1644(x text, y int default 3) returns text"
        " language sql as 'select x'"
    ),
    "create function opf1644(int, text) returns bool language sql as 'select true'",
    "create operator ### (leftarg = int, rightarg = text, function = opf1644)",
)
NO_FUNC = (
    "No function matches the given name and argument types. You might need to"
    " add explicit type casts."
)
USER_FUNC = {
    (
        "create rule r1644 as on insert to t1361 do also select f1644(new.x),"
        " s1361.g1644(new.y), new.x ### new.y, s1361.g1644(y => 1, x => 'q')"
    ): "CREATE RULE",
    "create rule r1644 as on update to t1361 do instead select nosuch.f(1)": (
        "3F000",
        'schema "nosuch" does not exist',
        "59",
        None,
        None,
    ),
    "create rule r1644 as on update to t1361 do instead select 1::s1361.nosuch[]": (
        "42704",
        'type "s1361.nosuch[]" does not exist',
        "62",
        None,
        None,
    ),
    "create rule r1644 as on update to t1361 do instead select f1644('x'::text)": (
        "42883",
        "function f1644(text) does not exist",
        "59",
        None,
        NO_FUNC,
    ),
    "create rule r1644 as on update to t1361 do instead select f1644(x => 1, y => 2)": (
        "42883",
        "function f1644(x => integer, y => integer) does not exist",
        "59",
        None,
        NO_FUNC,
    ),
    "create rule r1644 as on update to t1361 do instead select ### 1": (
        "42883",
        "operator does not exist: ### integer",
        "59",
        None,
        (
            "No operator matches the given name and argument type. You might need to"
            " add an explicit type cast."
        ),
    ),
}


@pytest.mark.backlog_fixed("RP-1644")
@pytest.mark.parametrize("query", list(USER_FUNC))
def test_rule_action_with_user_objects(dsn: str, query: str) -> None:
    """The user's objects are found, and a missing one is refused."""
    assert answer(dsn, query, USER_SETUP) == USER_FUNC[query]


@pytest.mark.backlog_fixed("RP-1644")
def test_user_operator_and_function_catalog_rows(dsn: str) -> None:
    """`oprcode` is the function's regproc; `pronargdefaults` counts defaults."""
    with psycopg.connect(dsn) as c:
        try:
            for s in USER_SETUP:
                c.execute(s)
            row = c.execute(
                "select oprcode::oid = (select oid from pg_proc where proname = 'opf1644'),"
                " oprcode::text from pg_operator where oprname = '###'"
            ).fetchone()
            assert row == (True, "opf1644")
            nd = c.execute(
                "select proname::text, pronargdefaults from pg_proc"
                " where proname in ('f1644', 'g1644') order by 1"
            ).fetchall()
            assert nd == [("f1644", 0), ("g1644", 1)]
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-1645")
def test_table_named_as_a_catalog(dsn: str) -> None:
    """A name is looked up in the schema the table is created in."""
    assert answer(dsn, "create table public.pg_class (zz int)", ()) == "CREATE TABLE"


@pytest.mark.backlog_fixed("RP-1646")
def test_with_recursive_forward_reference(dsn: str) -> None:
    """The items ran in `makeDependencyGraph`'s order, each after what it read."""
    query = "with recursive a1 as (select * from a2), a2 as (select 1 as q) select q from a1"
    assert answer(dsn, query, ()) == "SELECT 1"


# `analyzeCTETargetList`, `check_agglevels_and_constraints` and
# `checkWellFormedRecursion`.
OPEN_REC = {
    ("with recursive r(n) as (select 1 union all select n + 1.5 from r) select * from r"): (
        "42804",
        (
            'recursive query "r" column 1 has type integer in non-recursive term but'
            " type numeric overall"
        ),
        "32",
        None,
        "Cast the output of the non-recursive term to the correct type.",
    ),
    ("with recursive r(n) as (select 1 union all select max(n) + 1 from r) select * from r"): (
        "42P19",
        "aggregate functions are not allowed in a recursive query's recursive term",
        "51",
        None,
        None,
    ),
    "with recursive r(n) as (select n from r) select * from r": (
        "42P19",
        (
            'recursive query "r" does not have the form non-recursive-term UNION'
            " [ALL] recursive-term"
        ),
        "16",
        None,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1647")
@pytest.mark.parametrize("query", list(OPEN_REC))
def test_recursive_query_errors_positioned(dsn: str, query: str) -> None:
    """Each was unpositioned; each is positioned as on PostgreSQL."""
    assert answer(dsn, query, ()) == OPEN_REC[query]


# Found while fixing RP-1647: the self-reference refusals of
# `checkWellFormedRecursionWalker` (at the reference) and an explicit
# collation conflict across a UNION (`merge_collation_state`, at the
# second COLLATE) had no position either. Positions from PostgreSQL 15.20.
REC_REFS = {
    "with recursive r(n) as (select 1 union all select r.n from r, r r2) select * from r": (
        'recursive reference to query "r" must not appear more than once',
        "63",
    ),
    (
        "with recursive r(n) as (select 1 union all select n from r"
        " where n in (select n from r)) select * from r"
    ): ('recursive reference to query "r" must not appear within a subquery', "86"),
    (
        "with recursive r(n) as (select 1 union all select 1 from (select 1) x"
        " left join r on true) select * from r"
    ): ('recursive reference to query "r" must not appear within an outer join', "81"),
    (
        'with recursive r(n) as (select 1::text collate "C" union all'
        ' select n collate "POSIX" from r) select * from r'
    ): ('collation mismatch between explicit collations "C" and "POSIX"', "71"),
}


@pytest.mark.backlog_fixed("RP-1647")
@pytest.mark.parametrize("query", list(REC_REFS))
def test_recursive_reference_errors_positioned(dsn: str, query: str) -> None:
    """Each is positioned as on PostgreSQL."""
    got = answer(dsn, query, ())
    assert (got[1], got[2]) == REC_REFS[query]


@pytest.mark.backlog_fixed("RP-1648")
@pytest.mark.parametrize(
    "ddl",
    ["create table t2 (x nosuchtype)", "create rule r as on insert to t1361 do select nosuch"],
)
def test_plpgsql_ddl_error_internal_query(dsn: str, ddl: str) -> None:
    """The error was placed in the statement SPI parsed."""
    got = None
    with psycopg.connect(dsn) as c:
        c.execute("create table t1361 (x int)")
        try:
            c.execute(f"do $$ begin {ddl}; end $$")
        except psycopg.Error as e:
            got = (e.diag.internal_query, e.diag.internal_position)
        c.rollback()
    assert got == (ddl, str(ddl.index("nosuch") + 1))


@pytest.mark.backlog_fixed("RP-1649")
def test_view_over_temp_table_is_temporary(dsn: str) -> None:
    """`DefineView` made it temporary when its query used a temporary
    relation; it was a permanent view that outlived its table."""
    with psycopg.connect(dsn) as c:
        for s in SETUP:
            c.execute(s)
        c.execute("create view vt1361 as select p from tt1361")
        got = c.execute(
            "select relpersistence::text from pg_class where relname = 'vt1361'"
        ).fetchall()
        c.rollback()
    assert got == [("t",)]


@pytest.mark.backlog_fixed("RP-1649")
def test_temporary_views_as_postgres_makes_them(rust_pg: Any) -> None:
    """`CREATE TEMP VIEW` (refused before, 0A000), a view in `pg_temp`, and
    a view over a temporary table or view, each temporary, with the NOTICE
    `DefineView` raises; 42P16 with no position for one a non-temporary
    schema was written for; the CASCADE notices name them bare; and the
    session's end drops them. Each answer is a private PostgreSQL 15.20
    cluster's, measured 2026-12-22."""
    dsn = _dsn(rust_pg) + " dbname=postgres"
    out: list[Any] = []
    notices: list[str] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.add_notice_handler(lambda d: notices.append(d.message_primary or ""))
        for s in (
            "create schema ps1649",
            "create temp table tt1649 (p int)",
            "insert into tt1649 values (1)",
            "create view v1 as select p from tt1649",
            "create temp view v2 as select 1 as x",
            "create view pg_temp.v3 as select 2 as y",
            "create view v4 as select * from v2",
            "create view ps1649.v5 as select p from tt1649",
            "create view public.v6 as select p from tt1649",
            "create temp view ps1649.v7 as select 1",
            "select relname, relpersistence,"
            " relnamespace::regnamespace::text like 'pg_temp%'"
            " from pg_class where relname in ('v1','v2','v3','v4','v5','v6','v7')"
            " order by 1",
            "select * from v1",
            "select * from v4",
            "drop view v2",
            "drop view v2 cascade",
        ):
            try:
                cur = c.execute(s)
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
            except psycopg.Error as e:
                out.append((e.sqlstate, e.diag.message_primary, e.diag.statement_position))
    with psycopg.connect(dsn, autocommit=True) as c:
        out.append(
            c.execute(
                "select relname from pg_class where relname in ('v1','v2','v3','v4')"
            ).fetchall()
        )
        c.execute("drop schema ps1649")
    temp = "cannot create temporary relation in non-temporary schema"
    assert out == [
        "CREATE SCHEMA",
        "CREATE TABLE",
        "INSERT 0 1",
        "CREATE VIEW",
        "CREATE VIEW",
        "CREATE VIEW",
        "CREATE VIEW",
        ("42P16", temp, None),
        ("42P16", temp, None),
        ("42P16", temp, None),
        [("v1", "t", True), ("v2", "t", True), ("v3", "t", True), ("v4", "t", True)],
        [(1,)],
        [(1,)],
        ("2BP01", "cannot drop view v2 because other objects depend on it", None),
        "DROP VIEW",
        [],
    ]
    assert notices == [
        'view "v1" will be a temporary view',
        'view "v4" will be a temporary view',
        'view "v5" will be a temporary view',
        'view "v6" will be a temporary view',
        "drop cascades to view v4",
    ]
