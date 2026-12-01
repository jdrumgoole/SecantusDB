"""Gap tests of the divergences found while working RP-1217 (`CREATE RULE`
on a missing relation reported a position; fixed): the rule's relation lost
its `public.` schema in the 42P01, and a missing schema was a 42P01 rather
than 3F000 (RP-1359, fixed); an ON SELECT rule's `_RETURN` name was checked
before its relation was found and its action's shape checked (RP-1360,
fixed); a rule action's missing relation or column was not refused (RP-1361,
fixed); a rule on a system catalog was accepted (RP-1362, fixed); and a
`public.`-qualified missing relation lost its schema in every other
statement's 42P01 (RP-1363, fixed).

An answer is `(sqlstate, message, position)` for an error, or the command
tag. Each statement runs in a transaction that is rolled back, after the
setup statements it names, so no rule or table outlives it. The expected
answers were measured on PostgreSQL 15.20.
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
                return (e.sqlstate, e.diag.message_primary, e.diag.statement_position)
            return cur.statusmessage
        finally:
            c.rollback()


# `RangeVarGetRelid` names the relation as the statement wrote it, and a
# missing schema is `LookupExplicitNamespace`'s 3F000; neither has a position.
AS_WRITTEN = {
    "create rule r1217 as on insert to public.nosuch1217 do instead nothing": (
        "42P01",
        'relation "public.nosuch1217" does not exist',
        None,
    ),
    "create rule r1217 as on insert to pg_catalog.nosuch1217 do instead nothing": (
        "42P01",
        'relation "pg_catalog.nosuch1217" does not exist',
        None,
    ),
    "create rule r1217 as on insert to nosch1217.nosuch1217 do instead nothing": (
        "3F000",
        'schema "nosch1217" does not exist',
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1359")
@pytest.mark.parametrize("query", list(AS_WRITTEN))
def test_rule_relation_named_as_written(dsn: str, query: str) -> None:
    """The 42P01 named the bare relation, and a missing schema was a
    positioned 42P01; both are as `RangeVarGetRelid` raises them."""
    assert answer(dsn, query) == AS_WRITTEN[query]


TABLES = (
    "create table t1217 (x int)",
    "create table n1217 (x int)",
    "insert into n1217 values (1)",
)

# `DefineQueryRewrite` checks an ON SELECT rule's action, its event
# qualification and its target list before its name, and its name before
# whether the table can be converted (`n1217` is not empty).
RETURN_ORDER = {
    "create rule r1217 as on select to nosuch1217 do instead select 1": (
        "42P01",
        'relation "nosuch1217" does not exist',
        None,
    ),
    "create rule r1217 as on select to t1217 do instead nothing": (
        "0A000",
        "rules on SELECT must have action INSTEAD SELECT",
        None,
    ),
    "create rule r1217 as on select to t1217 where true do instead select 1 as x": (
        "0A000",
        "event qualifications are not implemented for rules on SELECT",
        None,
    ),
    "create rule r1217 as on select to t1217 do instead select 1 as y": (
        "42P17",
        'SELECT rule\'s target entry 1 has different column name from column "x"',
        None,
    ),
    "create rule r1217 as on select to n1217 do instead select 1 as x": (
        "42P17",
        'view rule for "n1217" must be named "_RETURN"',
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1360")
@pytest.mark.parametrize("query", list(RETURN_ORDER))
def test_return_name_checked_after_relation_and_shape(dsn: str, query: str) -> None:
    """The `_RETURN` name was checked when the statement was planned,
    before anything else; it is checked where `DefineQueryRewrite` does."""
    assert answer(dsn, query, *TABLES) == RETURN_ORDER[query]


# `transformRuleStmt` analyses each action before the rule is defined.
ACTION_NAMES = {
    "create rule r1217 as on insert to t1217 where nosuch1217 = 1 do instead nothing": (
        "42703",
        'column "nosuch1217" does not exist',
        "47",
    ),
    "create rule r1217 as on insert to t1217 do instead insert into nosuch1217 values (1)": (
        "42P01",
        'relation "nosuch1217" does not exist',
        "64",
    ),
    "create rule r1217 as on select to t1217 do instead select nosuchcol": (
        "42703",
        'column "nosuchcol" does not exist',
        "59",
    ),
}


@pytest.mark.backlog_fixed("RP-1361")
@pytest.mark.parametrize("query", list(ACTION_NAMES))
def test_rule_action_missing_name_refused(dsn: str, query: str) -> None:
    """An action naming a relation or column that does not exist was
    accepted, or met the `_RETURN` name check first; it is refused when the
    rule is created, at the name."""
    assert answer(dsn, query, *TABLES) == ACTION_NAMES[query]


DENIED = ("42501", 'permission denied: "pg_class" is a system catalog', None)

# `IsSystemRelation` is asked after the actions are analysed and before the
# rule's shape and name are checked. A system view's oid is not one
# `initdb` pins, so it is not a system catalog, and neither is a user's
# table of a catalog's name.
ON_CATALOG = {
    "create rule r1217 as on insert to pg_class do instead nothing": DENIED,
    "create rule r1217 as on insert to pg_catalog.pg_class do instead nothing": DENIED,
    "create or replace rule r1217 as on insert to pg_class do instead nothing": DENIED,
    "create rule r1217 as on select to pg_class do instead nothing": DENIED,
    "create rule r1217 as on select to pg_class do instead select 1": DENIED,
    "create rule r1217 as on insert to pg_class do instead select old.relname": (
        "42P17",
        "ON INSERT rule cannot use OLD",
        None,
    ),
    "create rule r1217 as on insert to public.pg_class do instead nothing": (
        "42P01",
        'relation "public.pg_class" does not exist',
        None,
    ),
    "create rule r1217 as on insert to pg_tables do instead nothing": "CREATE RULE",
    "create rule r1217 as on insert to s1217.pg_class do instead nothing": "CREATE RULE",
}


@pytest.mark.backlog_fixed("RP-1362")
@pytest.mark.parametrize("query", list(ON_CATALOG))
def test_rule_on_system_catalog_refused(dsn: str, query: str) -> None:
    """A rule on a system catalog was accepted; `DefineQueryRewrite`
    refuses it."""
    setup = ("create schema s1217", "create table s1217.pg_class (x int)")
    assert answer(dsn, query, *setup) == ON_CATALOG[query]


@pytest.mark.backlog_fixed("RP-1362")
def test_rule_on_system_catalog_with_mods_allowed(dsn: str) -> None:
    """`allow_system_table_mods` turns the check off, for its session."""
    query = "create rule r1217 as on insert to pg_class do instead nothing"
    assert answer(dsn, query, "set local allow_system_table_mods = on") == "CREATE RULE"
    assert answer(dsn, query, "set local allow_system_table_mods = off") == DENIED


PUBLIC_QUALIFIED = [
    "select * from public.nosuch1217",
    "insert into public.nosuch1217 values (1)",
    "alter table public.nosuch1217 add column y int",
    "create index on public.nosuch1217 (x)",
    "comment on table public.nosuch1217 is 'x'",
]


@pytest.mark.backlog_fixed("RP-1363")
@pytest.mark.parametrize("query", PUBLIC_QUALIFIED)
def test_public_qualified_missing_relation_named_as_written(dsn: str, query: str) -> None:
    """The 42P01 named the bare relation; PostgreSQL echoes it as the
    statement wrote it."""
    sqlstate, message, _ = answer(dsn, query)
    assert (sqlstate, message) == ("42P01", 'relation "public.nosuch1217" does not exist')
