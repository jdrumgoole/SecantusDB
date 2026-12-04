"""An untyped literal given to an `oid` parameter is read by `oidin` as the
call is analysed (RP-1319), with what was found while working it: the
clauses whose calls' literals were not coerced (RP-1531), an error in
RETURNING that left its write committed (RP-1532), `oidin` itself
(RP-1533), and a literal for a parameter of another type, in a catalog
function or a SQL function's body (RP-1534).

An answer is `(sqlstate, message, position)`, or the rows of a statement
that succeeds. Each was measured on PostgreSQL 15.20 (a private cluster,
2026-11-30).
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest


def run(conn: Any, query: str, params: Any = None) -> object:
    try:
        cur = conn.execute(query, params)
        return cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        return (e.sqlstate, e.diag.message_primary, e.diag.statement_position)


def answers(rust_pg: Any, queries: Any) -> dict[str, object]:
    with rust_pg.connect() as conn:
        conn.autocommit = True
        return {q: run(conn, q) for q in queries}


LITERALS: dict[str, object] = {
    "select pg_get_userbyid('')": ("22P02", 'invalid input syntax for type oid: ""', "24"),
    "select pg_get_userbyid(' abc ')": (
        "22P02",
        'invalid input syntax for type oid: " abc "',
        "24",
    ),
    "select pg_get_userbyid('-1')": [("unknown (OID=4294967295)",)],
    "select pg_get_userbyid('4294967296')": (
        "22003",
        'value "4294967296" is out of range for type oid',
        "24",
    ),
    "select pg_get_userbyid('pg_class'::regclass)": [("unknown (OID=1259)",)],
    "select pg_table_is_visible('pg_class')": (
        "22P02",
        'invalid input syntax for type oid: "pg_class"',
        "28",
    ),
    "select format_type('23', null)": [("integer",)],
    "select format_type('23', attnum) from pg_attribute where attrelid = 1259 and attnum = 1": [
        ("integer",)
    ],
    "select format_type('abc', atttypmod) from pg_attribute where false": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "20",
    ),
    "select pg_get_expr(adbin, 'abc') from pg_attrdef": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "27",
    ),
    "select pg_describe_object('1259', 'x', 0)": (
        "22P02",
        'invalid input syntax for type oid: "x"',
        "35",
    ),
    "select type from pg_identify_object('abc', '1259', 0)": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "37",
    ),
    "select has_table_privilege('pg_class', 'select')": [(True,)],
    "select pg_get_viewdef('pg_tables') is not null": [(True,)],
    "select 1 from pg_class where false and pg_table_is_visible('abc')": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "60",
    ),
    "select case when true then 1 else length(pg_get_userbyid('abc')::text) end": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "58",
    ),
    "select array[pg_get_userbyid('abc')]": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "30",
    ),
    "select 'é', pg_get_userbyid('abc')": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "29",
    ),
    "select nosuchcol, pg_get_userbyid('abc') from pg_class": (
        "42703",
        'column "nosuchcol" does not exist',
        "8",
    ),
    "select pg_get_userbyid('abc'), nosuchcol from pg_class": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "24",
    ),
    "select pg_get_userbyid('abc') from nosuchtable": (
        "42P01",
        'relation "nosuchtable" does not exist',
        "36",
    ),
    "select 1 where false and 'abc'::oid = 1": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "26",
    ),
    "select pg_get_userbyid('abc'::text)": (
        "42883",
        "function pg_get_userbyid(text) does not exist",
        "8",
    ),
    "select pg_get_userbyid(1.5)": (
        "42883",
        "function pg_get_userbyid(numeric) does not exist",
        "8",
    ),
    "select pg_get_userbyid(relname) from pg_class limit 1": (
        "42883",
        "function pg_get_userbyid(name) does not exist",
        "8",
    ),
    "select pg_catalog.pg_get_userbyid('abc'::text)": (
        "42883",
        "function pg_catalog.pg_get_userbyid(text) does not exist",
        "8",
    ),
    "select format_type('abc', 'x'::text)": (
        "42883",
        "function format_type(unknown, text) does not exist",
        "8",
    ),
    "select format_type(null, 'x'::text)": (
        "42883",
        "function format_type(unknown, text) does not exist",
        "8",
    ),
    "select pg_get_userbyid('abc', 'def')": (
        "42883",
        "function pg_get_userbyid(unknown, unknown) does not exist",
        "8",
    ),
    "select hashoid('x'::text)": ("42883", "function hashoid(text) does not exist", "8"),
    "select nosuchcol, pg_get_userbyid('abc'::text) from pg_class": (
        "42703",
        'column "nosuchcol" does not exist',
        "8",
    ),
}

CLAUSES: dict[str, object] = {
    "values (abs('x'))": ("22P02", 'invalid input syntax for type double precision: "x"', "13"),
    "values (1, abs('-1')), (2, abs('-2'))": [(1, 1.0), (2, 2.0)],
    "values (pg_get_userbyid('abc'))": ("22P02", 'invalid input syntax for type oid: "abc"', "25"),
    "select * from (values (pg_get_userbyid('abc'))) v": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "40",
    ),
    "select 1 limit abs('1')": [(1,)],
    "select 1 limit length(pg_get_userbyid('abc')::text)": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "39",
    ),
    "select 1 offset abs('x')": (
        "22P02",
        'invalid input syntax for type double precision: "x"',
        "21",
    ),
    "select sum(1) filter (where abs('x') > 1)": (
        "22P02",
        'invalid input syntax for type double precision: "x"',
        "33",
    ),
    "select sum(1) filter (where pg_table_is_visible('abc')) from pg_class where false": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "49",
    ),
    "select string_agg('a', 'b' order by abs('x'))": (
        "22P02",
        'invalid input syntax for type double precision: "x"',
        "41",
    ),
    "select row_number() over (order by pg_get_userbyid('abc')) from pg_class where false": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "52",
    ),
    "select row_number() over (partition by pg_get_userbyid('abc')) from pg_class where false": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "56",
    ),
    "select row_number() over w from pg_class where false "
    "window w as (order by pg_get_userbyid('abc'))": (
        "22P02",
        'invalid input syntax for type oid: "abc"',
        "92",
    ),
}

OIDIN: dict[str, object] = {
    "select ' 12 '::oid": [(12,)],
    "select '+5'::oid": [(5,)],
    "select '-1'::oid": [(4294967295,)],
    "select '-2147483648'::oid": [(2147483648,)],
    "select '-2147483649'::oid": ("22003", 'value "-2147483649" is out of range for type oid', "8"),
    "select '4294967296'::oid": ("22003", 'value "4294967296" is out of range for type oid', "8"),
    "select '99999999999999999999999'::oid": (
        "22003",
        'value "99999999999999999999999" is out of range for type oid',
        "8",
    ),
    "select ' abc '::oid": ("22P02", 'invalid input syntax for type oid: " abc "', "8"),
    "select '- 1'::oid": ("22P02", 'invalid input syntax for type oid: "- 1"', "8"),
}


@pytest.mark.backlog_fixed("RP-1319")
def test_a_literal_is_read_once_its_function_is_found(rust_pg: Any) -> None:
    """Fixed: the literal reached the function as a string, which answered
    NULL or `unknown (OID=-1)`, and an argument no overload takes was not
    42883. Coerced in PostgreSQL's order: after the names before it and the
    function's lookup, whether or not the call runs."""
    assert answers(rust_pg, LITERALS) == LITERALS


@pytest.mark.backlog_fixed("RP-1319")
def test_a_parameter_given_to_an_oid_parameter_is_an_oid(rust_pg: Any) -> None:
    """Fixed: an untyped `$1` there was `text`, so a bound `'t'` answered
    NULL. (A position is sent only where the statement holds the literal.)"""
    with rust_pg.connect() as conn:
        conn.autocommit = True
        got = [
            run(conn, "select format_type(%s, null)", ["23"]),
            run(conn, "select pg_get_userbyid(%s)", ["abc"]),
            run(conn, "select pg_stat_get_numscans(%s)", ["t"]),
            run(conn, "select pg_get_userbyid(%s::text)", ["10"]),
            run(conn, "prepare p as select format_type($1, null)"),
            run(conn, "select parameter_types::text from pg_prepared_statements where name = 'p'"),
            run(conn, "execute p('23')"),
            run(conn, "execute p('abc')"),
        ]
    assert got == [
        [("integer",)],
        ("22P02", 'invalid input syntax for type oid: "abc"', None),
        ("22P02", 'invalid input syntax for type oid: "t"', None),
        ("42883", "function pg_get_userbyid(text) does not exist", "8"),
        "PREPARE",
        [("{oid}",)],
        [("integer",)],
        ("22P02", 'invalid input syntax for type oid: "abc"', "11"),
    ]


@pytest.mark.backlog_fixed("RP-1319")
def test_a_user_function_of_the_name_takes_its_own_type(rust_pg: Any) -> None:
    """A call a user's function answers is not coerced for the built-in."""
    with rust_pg.connect() as conn:
        conn.autocommit = True
        conn.execute("create schema rp1319")
        conn.execute(
            "create function rp1319.pg_get_userbyid(text) returns text "
            "language sql as $$select 'mine'$$"
        )
        got = [
            run(conn, "select rp1319.pg_get_userbyid('abc')"),
            run(conn, "select pg_get_userbyid('abc')"),
        ]
    assert got == [
        [("mine",)],
        ("22P02", 'invalid input syntax for type oid: "abc"', "24"),
    ]


@pytest.mark.backlog_fixed("RP-1531")
def test_a_call_in_any_clause_has_its_literals_coerced(rust_pg: Any) -> None:
    """Fixed: the pass that coerces a call's untyped literals did not reach
    these clauses, so `values (abs('-1'))` was 0A000."""
    assert answers(rust_pg, CLAUSES) == CLAUSES


@pytest.mark.backlog_fixed("RP-1531")
def test_a_call_in_returning_or_on_conflict_has_its_literals_coerced(rust_pg: Any) -> None:
    bad = 'invalid input syntax for type double precision: "x"'
    expected: dict[str, object] = {
        "insert into rp1531 values (9, 1) returning abs('x')": ("22P02", bad, "48"),
        "insert into rp1531 values (9, 1) returning abs('-4')": [(4.0,)],
        "insert into rp1531 values (9, 1) on conflict (id) do update "
        "set n = abs('-7') returning n": [(7,)],
        "update rp1531 set n = 2 returning abs('x')": ("22P02", bad, "39"),
        "delete from rp1531 returning abs('x')": ("22P02", bad, "34"),
        "delete from rp1531 returning abs('-4')": [(4.0,)],
    }
    with rust_pg.connect() as conn:
        conn.autocommit = True
        conn.execute("create table rp1531 (id int primary key, n int)")
        got = {q: run(conn, q) for q in expected}
    assert got == expected


@pytest.mark.backlog_fixed("RP-1532")
def test_an_error_in_returning_undoes_the_write(rust_pg: Any) -> None:
    """Fixed: RETURNING was computed as its rows were sent, after an
    autocommit write had committed, so each of these failed and kept its
    write."""
    failed = ("22012", "division by zero", None)
    with rust_pg.connect() as conn:
        conn.autocommit = True
        conn.execute("create table rp1532 (id int primary key, n int)")
        conn.execute("create table rp1532_child (id int references rp1532 (id) on delete cascade)")
        got = [
            run(conn, "insert into rp1532 values (1, 0) returning 1 / n"),
            # The second row's error, after the first row's value.
            run(conn, "insert into rp1532 values (2, 1), (3, 0) returning 1 / n"),
            run(conn, "with w as (insert into rp1532 values (4, 0) returning 1 / n) table w"),
            run(conn, "select count(*) from rp1532"),
            run(conn, "insert into rp1532 values (6, 1)"),
            run(conn, "insert into rp1532_child values (6)"),
            run(conn, "update rp1532 set n = 0 returning 1 / n"),
            run(
                conn,
                "insert into rp1532 values (6, 1) on conflict (id) "
                "do update set n = 0 returning 1 / rp1532.n",
            ),
            run(conn, "delete from rp1532 returning 1 / (n - n)"),
            run(conn, "select id, n from rp1532"),
            run(conn, "select id from rp1532_child"),
            run(conn, "insert into rp1532 values (7, 1) returning id, 1 / n"),
        ]
    assert got == [
        failed,
        failed,
        failed,
        [(0,)],
        "INSERT 0 1",
        "INSERT 0 1",
        failed,
        failed,
        failed,
        [(6, 1)],
        [(6,)],
        [(7, 1)],
    ]


@pytest.mark.backlog_fixed("RP-1533")
def test_a_string_cast_to_oid_is_read_by_oidin(rust_pg: Any) -> None:
    """Fixed: a negative number was out of range, the message of one that
    is was the integer cast's, with no position, and a bad one was quoted
    without its blanks."""
    assert answers(rust_pg, OIDIN) == OIDIN


@pytest.mark.backlog_fixed("RP-1534")
def test_a_literal_for_a_parameter_of_another_type_is_coerced(rust_pg: Any) -> None:
    """Fixed: a catalog function's untyped literal was not read by its
    parameter type's input function, and a call its literals left
    ambiguous answered instead of 42725."""
    expected: dict[str, object] = {
        "select col_description('1259', 'x')": (
            "22P02",
            'invalid input syntax for type integer: "x"',
            "32",
        ),
        "select pg_get_indexdef('2662', 0, 'x')": (
            "22P02",
            'invalid input syntax for type boolean: "x"',
            "35",
        ),
        "select pg_size_pretty('5')": (
            "42725",
            "function pg_size_pretty(unknown) is not unique",
            "8",
        ),
        "select pg_get_viewdef('abc', null)": (
            "42725",
            "function pg_get_viewdef(unknown, unknown) is not unique",
            "8",
        ),
    }
    assert answers(rust_pg, expected) == expected


@pytest.mark.backlog_fixed("RP-1534")
def test_a_function_body_reads_a_literal_argument(rust_pg: Any) -> None:
    """Fixed: the check of a SQL function's body at CREATE did not type a
    function's literal argument by the parameter it is given to."""
    query = "create function rp1534() returns int language sql as $$select abs('x')::int$$"
    assert answers(rust_pg, [query]) == {
        query: ("22P02", 'invalid input syntax for type double precision: "x"', "67")
    }


@pytest.mark.backlog_fixed("RP-1535")
def test_an_expression_argument_is_looked_up_by_its_type(rust_pg: Any) -> None:
    """An argument analysis typed only through `upper`'s text overload, or
    an ARRAY constructor, reached the function untyped; the call is now
    looked up by that type, 42883 at the call."""
    expected: dict[str, object] = {
        "select pg_get_userbyid(upper('x'))": (
            "42883",
            "function pg_get_userbyid(text) does not exist",
            "8",
        ),
        "select pg_get_userbyid(array[1])": (
            "42883",
            "function pg_get_userbyid(integer[]) does not exist",
            "8",
        ),
        "select pg_get_userbyid(lower('x'))": (
            "42883",
            "function pg_get_userbyid(text) does not exist",
            "8",
        ),
        "select pg_get_userbyid(array['a'])": (
            "42883",
            "function pg_get_userbyid(text[]) does not exist",
            "8",
        ),
        "select pg_typeof(upper('x')), pg_typeof(lower('x'))": [("text", "text")],
    }
    assert answers(rust_pg, expected) == expected


@pytest.mark.backlog_fixed("RP-1536")
def test_a_missing_object_named_to_a_catalog_function(rust_pg: Any) -> None:
    """A catalog function given a name looked it up as it ran: a missing
    database was 3D000, and none of these errors had a position (RP-1536).
    `pg_database_size('nosuchdb')` answered a size, and the others pointed
    at the literal."""
    expected: dict[str, object] = {
        "select pg_get_viewdef('nosuch')": ("42P01", 'relation "nosuch" does not exist', None),
        "select pg_database_size('nosuchdb')": (
            "3D000",
            'database "nosuchdb" does not exist',
            None,
        ),
        "select has_table_privilege('nosuch', 'select')": (
            "42P01",
            'relation "nosuch" does not exist',
            None,
        ),
        "select pg_has_role('nosuch', 'member')": (
            "42704",
            'role "nosuch" does not exist',
            None,
        ),
    }
    assert answers(rust_pg, expected) == expected


@pytest.mark.backlog_fixed("RP-1536")
def test_a_name_looked_up_as_the_function_runs_has_no_position(rust_pg: Any) -> None:
    """The `text` / `name` forms find their object as the function runs
    (`get_database_oid`, `get_role_oid`, `convert_table_name`), with no
    position; a `regclass` argument is read by `regclassin` as the call is
    analysed, at the literal. `pg_database_size(oid)` answers NULL for an
    oid no database has, and every form is strict (RP-1536)."""
    missing_relation = ("42P01", 'relation "nosuch" does not exist', None)
    expected: dict[str, object] = {
        "select pg_get_viewdef('nosuch', true)": missing_relation,
        "select pg_get_viewdef('nosuch'::regclass)": (
            "42P01",
            'relation "nosuch" does not exist',
            "23",
        ),
        "select has_table_privilege('nosuch'::regclass, 'select')": (
            "42P01",
            'relation "nosuch" does not exist',
            "28",
        ),
        "select has_table_privilege('postgres', 'nosuch', 'select')": missing_relation,
        "select has_column_privilege('nosuch', 'a', 'select')": missing_relation,
        "select 1 from pg_class where has_table_privilege('nosuch', 'select')": missing_relation,
        "select has_table_privilege('nosch.t', 'select')": (
            "3F000",
            'schema "nosch" does not exist',
            None,
        ),
        "select pg_has_role('postgres', 'nosuch', 'member')": (
            "42704",
            'role "nosuch" does not exist',
            None,
        ),
        "select pg_database_size('')": ("3D000", 'database "" does not exist', None),
        "select pg_database_size(99999::oid), pg_database_size(null::name), "
        "pg_database_size(null::oid)": [(None, None, None)],
        "select pg_database_size('template1') > 0, pg_database_size(1) > 0": [(True, True)],
        "select pg_relation_size('nosuch')": (
            "42P01",
            'relation "nosuch" does not exist',
            "25",
        ),
    }
    assert answers(rust_pg, expected) == expected
