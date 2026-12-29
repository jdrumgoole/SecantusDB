"""RP-1220: a schema's types share one name space whatever their kind
(`pg_type`'s unique index on `(typname, typnamespace)`), and the
divergences found while working it.

Fixed with it: a relation's name checked by only some of the statements
that take one (RP-1381), CREATE FOREIGN TABLE IF NOT EXISTS making an
ordinary table foreign (RP-1382), a foreign table's schema ignored
(RP-1383), a base type made by a role that is no superuser (RP-1384) and
two answers of CREATE OR REPLACE VIEW and CREATE MATERIALIZED VIEW IF NOT
EXISTS (RP-1385). ALTER TABLE ... SET SCHEMA was fixed later (RP-1376),
a multirange's own name (RP-1377), and a SQL function's shell parameter
(RP-1378, with its shell result RP-1861 and a shell's array RP-1862),
and a foreign table's renames and comment (RP-1379, with RENAME COLUMN's
unpositioned 42703 RP-1863), and a shell column's type named as
written (RP-1380). Open: RP-1860.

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
    "reset role",
    "reset search_path",
    "drop foreign data wrapper if exists w1220 cascade",
    "drop schema if exists s1220 cascade",
    "drop schema if exists o1220 cascade",
    "drop table if exists t1220",
    "drop role if exists r1220",
]

_ROW_TYPE_HINT = (
    "A relation has an associated type of the same name, so you must use a "
    "name that doesn't conflict with any existing type."
)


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
    """Each statement's answer, after `_DROP` and `create schema s1220`."""
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [*_DROP, "create schema s1220"]:
            c.execute(q)
        return [_answer(c, q) for q in statements]


def _exists(name: str, hint: str | None = None) -> tuple[str, str, None, str | None]:
    return ("42710", f'type "{name}" already exists', None, hint)


# What holds the name `n`: a range's multirange is `n` for the range `b`.
_HOLD = {
    "composite": "create type {n} as (a int)",
    "domain": "create domain {n} as int",
    "enum": "create type {n} as enum ('a')",
    "index": "create table s1220.t_{b} (a int); create index {b} on s1220.t_{b} (a)",
    "matview": "create materialized view {n} as select 1 as a",
    "multirange": "create type s1220.{b} as range (subtype = int4)",
    "range": "create type {n} as range (subtype = int4)",
    "sequence": "create sequence {n}",
    "shell": "create type {n}",
    "table": "create table {n} (a int)",
    "view": "create view {n} as select 1 as a",
}


def _rename(kind: str, word: str = "type") -> str:
    made = _HOLD[kind].replace("{n}", "s1220.z_{bare}")
    return f"{made}; alter {word} s1220.z_{{bare}} rename to {{bare}}"


def _move(kind: str, word: str = "type") -> str:
    made = _HOLD[kind].replace("{n}", "o1220.{bare}")
    return f"{made}; alter {word} o1220.{{bare}} set schema s1220"


# The statements that take the name, in the order of a `_TAKEN` row.
_TAKE = {
    "base": "create type {n} (input = nosuch_in, output = nosuch_out)",
    "composite": _HOLD["composite"],
    "ctas": "create table {n} as select 1 as a",
    "domain": _HOLD["domain"],
    "enum": _HOLD["enum"],
    "matview": _HOLD["matview"],
    "move_composite": _move("composite"),
    "move_domain": _move("domain", "domain"),
    "move_enum": _move("enum"),
    "move_range": _move("range"),
    "range": _HOLD["range"],
    "rename_composite": _rename("composite"),
    "rename_domain": _rename("domain", "domain"),
    "rename_enum": _rename("enum"),
    "rename_range": _rename("range"),
    "rename_table": _rename("table", "table"),
    "rename_view": _rename("view", "view"),
    "sequence": _HOLD["sequence"],
    "shell": _HOLD["shell"],
    "table": _HOLD["table"],
    "table_ine": "create table if not exists {n} (a int)",
    "view": _HOLD["view"],
}

_CODES = {
    "T": "42710 type exists",
    "H": "42710 type exists, with the row type's hint",
    "S": "42710 type exists in schema",
    "R": "42P07 relation exists",
    "Q": "42P07 relation exists in schema",
    "N": "42710 no shell to complete",
    "F": "42883 no such function",
    "-": "done",
}

_TYPE = "TTHTTHSSSSTTTTTTTHTHHH"
_RELATION = "TTRTTRSSSSTRTTTRRRTR-R"
_RELATION_WITHOUT_TYPE = "NRR--RQ----R---RRR-R-R"
_SHELL = "F-----SSSS-TTTTTT-T---"

# Each holder's answers on PostgreSQL 15.20, one per `_TAKE` statement.
_TAKEN = {
    "composite": _RELATION,
    "domain": _TYPE,
    "enum": _TYPE,
    "index": _RELATION_WITHOUT_TYPE,
    "matview": _RELATION,
    "multirange": _TYPE,
    "range": _TYPE,
    "sequence": _RELATION_WITHOUT_TYPE,
    "shell": _SHELL,
    "table": _RELATION,
    "view": _RELATION,
}


def _code(answer: Any, name: str) -> str:
    if not isinstance(answer, tuple):
        return "done"
    state, message, _, hint = answer
    known = {
        ("42710", f'type "{name}" already exists', None): "T",
        ("42710", f'type "{name}" already exists', _ROW_TYPE_HINT): "H",
        ("42710", f'type "{name}" already exists in schema "s1220"', None): "S",
        ("42P07", f'relation "{name}" already exists', None): "R",
        ("42P07", f'relation "{name}" already exists in schema "s1220"', None): "Q",
        ("42883", "function nosuch_in(cstring) does not exist", None): "F",
    }
    if state == "42710" and message == f'type "{name}" does not exist' and hint:
        return _CODES["N"]
    code = known.get((state, message, hint))
    return _CODES[code] if code else repr(answer)


@pytest.mark.backlog_fixed("RP-1220")
@pytest.mark.backlog_fixed("RP-1381")
@pytest.mark.parametrize("holder", sorted(_HOLD))
def test_name_taken_by_every_kind(dsn: str, holder: str) -> None:
    """Each kind of type and relation held its name in a schema against
    every statement that takes one: another kind's CREATE, RENAME and SET
    SCHEMA made a second type or relation of the name, or answered XX000,
    and a new type over a shell left the shell beside it."""
    got: dict[str, str] = {}
    extra: dict[str, list[Any]] = {}
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _DROP:
            c.execute(q)
        for q in ("create schema s1220", "create schema o1220"):
            c.execute(q)
        for i, (take, statement) in enumerate(_TAKE.items()):
            base = f"n{i:02d}x"
            bare = f"{base}_multirange" if holder == "multirange" else base
            names = {"n": f"s1220.{bare}", "b": base, "bare": bare}
            *setup, last = f"{_HOLD[holder]}; {statement}".format(**names).split("; ")
            for q in setup:
                c.execute(q)
            got[take] = _code(_answer(c, last), bare)
            rows = c.execute(
                "select typtype::text from pg_type"
                " where typname = %s and typnamespace = 's1220'::regnamespace",
                (bare,),
            ).fetchall()
            if len(rows) > 1:
                extra[take] = rows
    assert got == {t: _CODES[k] for t, k in zip(_TAKE, _TAKEN[holder], strict=True)}
    assert extra == {}


@pytest.mark.backlog_fixed("RP-1220")
def test_new_type_completes_a_shell(dsn: str) -> None:
    """A new type of any kind over a shell completed it (`TypeCreate`),
    keeping its oid, and a rollback brought the shell back."""
    for make in (
        "create type s1220.k as enum ('x')",
        "create type s1220.k as (a int)",
        "create domain s1220.k as int",
        "create type s1220.k as range (subtype = int4)",
        "create table s1220.k (a int)",
        "create view s1220.k as select 1 as a",
    ):
        with psycopg.connect(dsn, autocommit=True) as c:
            for q in [*_DROP, "create schema s1220", "create type s1220.k"]:
                c.execute(q)
            oid = "select oid, typisdefined from pg_type where typname = 'k'"
            shell = c.execute(oid).fetchall()
            with c.transaction(force_rollback=True):
                c.execute(make)
            undone = c.execute(oid).fetchall()
            c.execute(make)
            assert (make, undone) == (make, shell)
            assert (make, c.execute(oid).fetchall()) == (make, [(shell[0][0], True)])


@pytest.mark.backlog_fixed("RP-1220")
def test_only_its_owner_completes_a_shell(dsn: str) -> None:
    """Another role's type over a shell was 42501, and made nothing."""
    owner = ("42501", "must be owner of type k", None, None)
    got = answers(
        dsn,
        [
            "create type s1220.k",
            "create role r1220",
            "grant all on schema s1220 to r1220",
            "set role r1220",
            "create type s1220.k as enum ('x')",
            "create domain s1220.k as int",
            "create table s1220.k (a int)",
            "create view s1220.k as select 1 as a",
            "reset role",
            "select typtype::text from pg_type where typname = 'k'",
            "select relname::text from pg_class where relname = 'k'",
            "drop schema s1220 cascade",
        ],
    )
    assert got[4:8] == [owner] * 4
    assert got[9:11] == [[("p",)], []]


@pytest.mark.backlog_fixed("RP-1220")
def test_multirange_name_and_order_of_checks(dsn: str) -> None:
    """A range found its multirange's name free too; a type's name was
    checked before its base or field types, a relation's after its query
    was analysed but before it ran, and before its foreign keys."""
    got = answers(
        dsn,
        [
            "create type s1220.a_multirange as enum ('x')",
            "create type s1220.a as range (subtype = int4)",
            "create type s1220.g as enum ('x')",
            "create domain s1220.g as nosuch",
            "create type s1220.g as (a nosuch)",
            "create table s1220.g (a nosuch)",
            "create table s1220.g (a int references nosuch)",
            "create table s1220.g as select 1 / (a - 1) as x from (values (1), (2)) v(a)",
            "create view s1220.g as select nosuch",
            "create or replace view s1220.g as select 1 as a",
            "create sequence if not exists s1220.g",
            "create type pg_temp.tu as enum ('x')",
            "create temp table tu (a int)",
            "drop type pg_temp.tu",
        ],
    )
    assert got[1] == (
        "42710",
        'type "a_multirange" already exists',
        'Failed while creating a multirange type for type "a".',
        "You can manually specify a multirange type name using the "
        '"multirange_type_name" attribute.',
    )
    assert got[3:5] == [_exists("g")] * 2
    assert got[5] == ("42704", 'type "nosuch" does not exist', None, None)
    assert got[6:8] == [_exists("g", _ROW_TYPE_HINT)] * 2
    assert got[8] == ("42703", 'column "nosuch" does not exist', None, None)
    assert got[9:11] == [_exists("g", _ROW_TYPE_HINT)] * 2
    assert got[12] == _exists("tu", _ROW_TYPE_HINT)


@pytest.mark.backlog_fixed("RP-1382")
def test_foreign_table_if_not_exists_leaves_the_table(dsn: str) -> None:
    """CREATE FOREIGN TABLE IF NOT EXISTS over an ordinary table left it
    as it was. It was made foreign: its rows could not be read, and DROP
    FOREIGN DATA WRAPPER ... CASCADE dropped it. A taken name was also
    answered before a missing server."""
    got = answers(
        dsn,
        [
            "create foreign data wrapper w1220",
            "create server sv1220 foreign data wrapper w1220",
            "create table t1220 (a int)",
            "insert into t1220 values (7)",
            "create foreign table if not exists t1220 (a int) server sv1220",
            "create foreign table if not exists t1220 (a int) server nosuch",
            "create foreign table t1220 (a int) server nosuch",
            "select relkind::text from pg_class where relname = 't1220'",
            "select a from t1220",
            "drop foreign data wrapper w1220 cascade",
            "select a from t1220",
        ],
    )
    assert got[4:] == [
        "CREATE FOREIGN TABLE",
        "CREATE FOREIGN TABLE",
        ("42P07", 'relation "t1220" already exists', None, None),
        [("r",)],
        [(7,)],
        "DROP FOREIGN DATA WRAPPER",
        [(7,)],
    ]


@pytest.mark.backlog_fixed("RP-1383")
def test_foreign_table_is_made_in_its_schema(dsn: str) -> None:
    """A foreign table was made in the schema named, or the search path's
    first (each made it in `public`), its name was checked there, and the
    schema's DROP took it."""
    got = answers(
        dsn,
        [
            "create foreign data wrapper w1220",
            "create server sv1220 foreign data wrapper w1220",
            "create foreign table s1220.f1 (a int) server sv1220",
            "set search_path = s1220",
            "create foreign table f2 (a int) server sv1220",
            "reset search_path",
            "select foreign_table_schema::text, foreign_table_name::text"
            " from information_schema.foreign_tables order by 1, 2",
            "create type s1220.ft as enum ('x')",
            "create foreign table s1220.ft (a int) server sv1220",
            "create foreign table nosuch1220.f (a int) server sv1220",
            "drop type s1220.ft",
            "drop schema s1220",
            "drop schema s1220 cascade",
            "select relname::text from pg_class where relkind = 'f'",
        ],
    )
    assert got[6] == [("s1220", "f1"), ("s1220", "f2")]
    assert got[8:] == [
        _exists("ft", _ROW_TYPE_HINT),
        ("3F000", 'schema "nosuch1220" does not exist', None, None),
        "DROP TYPE",
        (
            "2BP01",
            "cannot drop schema s1220 because other objects depend on it",
            "foreign table s1220.f1 depends on schema s1220\n"
            "foreign table s1220.f2 depends on schema s1220",
            "Use DROP ... CASCADE to drop the dependent objects too.",
        ),
        "DROP SCHEMA",
        [],
    ]


@pytest.mark.backlog_fixed("RP-1384")
def test_only_a_superuser_makes_a_base_type(dsn: str) -> None:
    """A shell or a base type made by any other role was 42501, asked
    before its name was looked at."""
    got = answers(
        dsn,
        [
            "create type s1220.e as enum ('x')",
            "create role r1220",
            "grant all on schema s1220 to r1220",
            "set role r1220",
            "create type s1220.zz",
            "create type s1220.e",
            "create type s1220.zz (input = a, output = b)",
            "reset role",
            "drop schema s1220 cascade",
        ],
    )
    refused = ("42501", "must be superuser to create a base type", None, None)
    assert got[4:7] == [refused] * 3


@pytest.mark.backlog_fixed("RP-1385")
def test_replace_view_over_another_kind_and_matview_tag(dsn: str) -> None:
    """CREATE OR REPLACE VIEW over another kind of relation was 42809, and
    CREATE MATERIALIZED VIEW IF NOT EXISTS over any relation answered its
    own tag."""
    got = answers(
        dsn,
        [
            "create table s1220.t (a int)",
            "create type s1220.c as (a int)",
            "create index ti on s1220.t (a)",
            "create or replace view s1220.t as select 1 as a",
            "create or replace view s1220.c as select 1 as a",
            "create or replace view s1220.ti as select 1 as a",
            "create materialized view if not exists s1220.t as select 1 as a",
            "create materialized view if not exists s1220.c as select 1 as a",
            "create table if not exists s1220.c as select 1 as a",
        ],
    )
    assert got[3:] == [
        ("42809", '"t" is not a view', None, None),
        ("42809", '"c" is not a view', None, None),
        ("42809", '"ti" is not a view', None, None),
        "CREATE MATERIALIZED VIEW",
        "CREATE MATERIALIZED VIEW",
        "CREATE TABLE AS",
    ]


@pytest.mark.backlog_fixed("RP-1376")
def test_alter_table_set_schema(dsn: str) -> None:
    """ALTER TABLE ... SET SCHEMA moved a table and its row type, once no
    relation and then no type held the name there."""
    got = answers(
        dsn,
        [
            "create schema o1220",
            "create table s1220.t (a int)",
            "create table o1220.t (a int)",
            "alter table s1220.t set schema o1220",
            "drop table o1220.t",
            "create type o1220.t as enum ('x')",
            "alter table s1220.t set schema o1220",
            "drop type o1220.t",
            "alter table s1220.t set schema o1220",
            "select 'o1220.t'::regtype::text, 'o1220.t'::regclass::text",
        ],
    )
    assert [got[3], got[6], got[8], got[9]] == [
        ("42P07", 'relation "t" already exists in schema "o1220"', None, None),
        ("42710", 'type "t" already exists in schema "o1220"', None, None),
        "ALTER TABLE",
        [("o1220.t", "o1220.t")],
    ]


@pytest.mark.backlog_fixed("RP-1377")
def test_multirange_keeps_its_name(dsn: str) -> None:
    """A range's multirange took `multirange_type_name`, and kept its
    name when the range was renamed."""
    got = answers(
        dsn,
        [
            "create type s1220.r as range (subtype = int4, multirange_type_name = s1220.mr)",
            "create type s1220.q as range (subtype = int4)",
            "alter type s1220.q rename to q2",
            "select typname::text from pg_type where typtype = 'm'"
            " and typnamespace = 's1220'::regnamespace order by 1",
        ],
    )
    assert got[3] == [("mr",), ("q_multirange",)]


@pytest.mark.backlog_fixed("RP-1378")
def test_sql_function_refuses_a_shell_parameter(dsn: str) -> None:
    """A SQL function could take a shell type: every parameter is checked,
    whatever its mode, a procedure's too, a bare name through the search
    path, each where it stands -- before the result's type is looked up."""
    shell = ("42P13", "SQL function cannot accept shell type s1220.c", None, None)
    got = answers(
        dsn,
        [
            "create type s1220.c",
            "create function s1220.f(s1220.c) returns int language sql as 'select 1'",
            "create function s1220.f(int, out s1220.c) language sql as 'select null'",
            "create procedure s1220.p(s1220.c) language sql as 'select 1'",
            "create function s1220.f(s1220.c) returns s1220.nope language sql as 'select 1'",
            "set search_path = s1220, public",
            "create function s1220.f(c) returns int language sql as 'select 1'",
            "reset search_path",
            "select count(*) from pg_proc where pronamespace = 's1220'::regnamespace",
        ],
    )
    assert got[1:5] == [shell] * 4
    assert got[6] == ("42P13", "SQL function cannot accept shell type c", None, None)
    assert got[8] == [(0,)]


@pytest.mark.backlog_fixed("RP-1861")
def test_sql_function_refuses_a_shell_result(dsn: str) -> None:
    """A SQL function could return a shell type."""
    got = answers(
        dsn,
        [
            "create type s1220.c",
            "create function s1220.g() returns s1220.c language sql as 'select null'",
        ],
    )
    assert got[1] == ("42P13", "SQL function cannot return shell type s1220.c", None, None)


@pytest.mark.backlog_fixed("RP-1862")
def test_a_shells_array_is_no_routine_type(dsn: str) -> None:
    """A shell's `[]` named a routine's parameter or result type; a shell
    has no array type, so it does not exist (the result's name quoted, as
    `compute_return_type` writes it)."""
    got = answers(
        dsn,
        [
            "create type s1220.c",
            "create function s1220.f(s1220.c[]) returns int language sql as 'select 1'",
            "create function s1220.h(s1220.c[]) returns int language plpgsql"
            " as 'begin return 1; end'",
            "create function s1220.g() returns s1220.c[] language sql as 'select null'",
        ],
    )
    gone = ("42704", "type s1220.c[] does not exist", None, None)
    assert got[1:3] == [gone, gone]
    assert got[3] == ("42704", 'type "s1220.c[]" does not exist', None, None)


@pytest.mark.backlog_fixed("RP-1860")
def test_plpgsql_function_refuses_a_pseudo_type(dsn: str) -> None:
    """A PL/pgSQL function took or returned no pseudo-type but a
    polymorphic one (and `void`, `record` or a trigger as its result)."""
    got = answers(
        dsn,
        [
            "create function s1220.f(cstring) returns int language plpgsql"
            " as 'begin return 1; end'",
            "create function s1220.g() returns cstring language plpgsql"
            " as 'begin return null; end'",
            "create type s1220.c",
            "create function s1220.h(s1220.c) returns int language plpgsql"
            " as 'begin return 1; end'",
        ],
    )
    assert got[0] == ("0A000", "PL/pgSQL functions cannot accept type cstring", None, None)
    assert got[1] == ("0A000", "PL/pgSQL functions cannot return type cstring", None, None)
    assert got[3] == ("0A000", "PL/pgSQL functions cannot accept type s1220.c", None, None)


@pytest.mark.backlog_fixed("RP-1860")
def test_plpgsql_pseudo_type_matrix(dsn: str) -> None:
    """`plpgsql_validator` checked the result first, then every argument of
    any mode, and let `record` and polymorphic arguments through (PostgreSQL
    15.20's answers)."""
    body = " language plpgsql as 'begin return null; end'"
    got = answers(
        dsn,
        [
            'create function s1220.m1(x "any") returns int' + body,
            "create function s1220.m2(out x cstring)" + body,
            "create function s1220.m3(out x void)" + body,
            "create function s1220.m4(x int, out y int, out z cstring)" + body,
            "create function s1220.m5() returns table(a cstring)" + body,
            "create function s1220.m6(x record[]) returns int" + body,
            "create function s1220.m7(x record) returns int" + body,
            "create function s1220.m8(x anyelement) returns int" + body,
            "create function s1220.m9() returns trigger" + body,
            "create procedure s1220.m10(x cstring) language plpgsql as 'begin end'",
        ],
    )
    assert got[:6] == [
        ("0A000", 'PL/pgSQL functions cannot accept type "any"', None, None),
        ("0A000", "PL/pgSQL functions cannot return type cstring", None, None),
        ("0A000", "PL/pgSQL functions cannot accept type void", None, None),
        ("0A000", "PL/pgSQL functions cannot accept type cstring", None, None),
        ("0A000", "PL/pgSQL functions cannot return type cstring", None, None),
        ("0A000", "PL/pgSQL functions cannot accept type record[]", None, None),
    ]
    assert got[6:9] == ["CREATE FUNCTION"] * 3
    assert got[9] == ("0A000", "PL/pgSQL functions cannot accept type cstring", None, None)


@pytest.mark.backlog_fixed("RP-1379")
def test_foreign_table_rename_and_comment(dsn: str) -> None:
    """A foreign table and its columns were renamed, and it took a comment."""
    got = answers(
        dsn,
        [
            "create foreign data wrapper w1220",
            "create server sv1220 foreign data wrapper w1220",
            "create foreign table s1220.f (a int) server sv1220",
            "comment on foreign table s1220.f is 'hello'",
            "select obj_description('s1220.f'::regclass)",
            "alter foreign table s1220.f rename column a to b",
            "alter foreign table s1220.f rename to g",
            "select relname::text from pg_class where relkind = 'f'",
        ],
    )
    assert got[3:] == [
        "COMMENT",
        [("hello",)],
        "ALTER FOREIGN TABLE",
        "ALTER FOREIGN TABLE",
        [("g",)],
    ]


@pytest.mark.backlog_fixed("RP-1379")
def test_foreign_table_statements_check_the_kind(dsn: str) -> None:
    """COMMENT ON [FOREIGN] TABLE and ALTER FOREIGN TABLE ... RENAME TO
    refused a relation of the other kind by its bare name; RENAME COLUMN
    (`renameatt`) took any relation with columns, answered as the
    statement named it."""
    got = answers(
        dsn,
        [
            "create foreign data wrapper w1220",
            "create server sv1220 foreign data wrapper w1220",
            "create foreign table s1220.f (a int) server sv1220",
            "create table s1220.t (a int)",
            "create view s1220.v as select 1 as a",
            "comment on table s1220.f is 'x'",
            "comment on foreign table s1220.t is 'x'",
            "comment on foreign table s1220.nosuch is 'x'",
            "alter foreign table s1220.t rename to u",
            "alter foreign table s1220.v rename to w",
            "alter foreign table s1220.t add column z int",
            "alter foreign table s1220.t rename column a to b",
            "alter foreign table s1220.f rename to t",
            "alter table s1220.f rename to h",
            "alter table s1220.h rename column a to c",
            "select relname::text, relkind::text from pg_class"
            " where relnamespace = 's1220'::regnamespace order by 1",
        ],
    )
    assert got[5:] == [
        ("42809", '"f" is not a table', None, None),
        ("42809", '"t" is not a foreign table', None, None),
        ("42P01", 'relation "s1220.nosuch" does not exist', None, None),
        ("42809", '"t" is not a foreign table', None, None),
        ("42809", '"v" is not a foreign table', None, None),
        ("42809", '"t" is not a foreign table', None, None),
        "ALTER FOREIGN TABLE",
        ("42P07", 'relation "t" already exists', None, None),
        "ALTER TABLE",
        "ALTER TABLE",
        [("h", "f"), ("t", "r"), ("v", "v")],
    ]


@pytest.mark.backlog_fixed("RP-1863")
def test_rename_missing_column_unpositioned(dsn: str) -> None:
    """RENAME COLUMN of a missing column was 42703 with no position
    (`renameatt_internal` looks the name up outside any expression)."""
    answers(dsn, ["create table s1220.t (a int)"])
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in [
            "alter table s1220.t rename column nosuch to b",
            "alter foreign table s1220.t rename column nosuch to b",
        ]:
            with pytest.raises(psycopg.errors.UndefinedColumn) as e:
                c.execute(q)
            d = e.value.diag
            assert (d.message_primary, d.statement_position) == (
                'column "nosuch" does not exist',
                None,
            )


@pytest.mark.backlog_fixed("RP-1380")
def test_shell_column_type_named_as_written(dsn: str) -> None:
    """A column of a shell type named the type as the statement wrote it
    (`TypeNameToString`), at the type: a shell's array, which it does not
    have, does not exist. A bare name stays bare though the search path
    finds it in `s1220`."""
    cases = [
        ("create table s1220.t (x s1220.sh)", "s1220.sh", 'type "s1220.sh" is only a shell'),
        ("create table s1220.t (x s1220.sh[])", "s1220.sh", 'type "s1220.sh[]" does not exist'),
        ("create table s1220.t (x S1220.SH)", "S1220.SH", 'type "s1220.sh" is only a shell'),
        ("create table s1220.t (x s1220.sh array)", "s1220.sh", 'type "s1220.sh[]" does not exist'),
        ('create table s1220.t (x s1220."Sh")', 's1220."Sh"', 'type "s1220.Sh" is only a shell'),
        ("create table t (a int, x sh)", "sh)", 'type "sh" is only a shell'),
        ("create table t (x sh[])", "sh[", 'type "sh[]" does not exist'),
        ("create temp table t (x sh)", "sh)", 'type "sh" is only a shell'),
    ]
    answers(dsn, ["create type s1220.sh", 'create type s1220."Sh"'])
    got = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set search_path = s1220, public")
        for q, _, _ in cases:
            try:
                c.execute(q)
                got.append(q)
            except psycopg.Error as e:
                d = e.diag
                got.append((e.sqlstate, d.message_primary, d.statement_position))
    assert got == [("42704", m, str(q.index(at) + 1)) for q, at, m in cases]
