"""Gap tests of the divergences found while working RP-1089 (a set
operation's unmatched column types were not refused by a statement that only
analyses its query; fixed): a set operation's untyped literal was read as
the other side's type only when the set operation ran (RP-1216, fixed), and
after a later column's type mismatch (RP-1357, fixed), and `CREATE RULE`
on a missing relation reported a position PostgreSQL does not (RP-1217,
fixed).

An answer is `(sqlstate, message, position)` for an error, or the command
tag. The expected answers were measured on PostgreSQL 15.20, and none needs
an object.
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
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop view if exists v1089n")


def answer(dsn: str, query: str) -> Any:
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("deallocate all")
        try:
            cur = c.execute(query)
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary, e.diag.statement_position)
        return cur.statusmessage


# `transformSetOperationTree` coerces an `unknown` Const side to the
# column's common type, which reads it with the type's input function.
LITERAL = {
    "explain select 'a' union select 1": "16",
    "prepare p1089n as select 'a' union select 1": "26",
    "create view v1089n as select 'a' union select 1": "30",
}


@pytest.mark.backlog_fixed("RP-1216")
@pytest.mark.parametrize("query", list(LITERAL))
def test_set_op_untyped_literal_read_at_analysis(dsn: str, query: str) -> None:
    """The untyped literal was read as integer only when the set operation
    ran; it is read when the query is analysed."""
    assert answer(dsn, query) == (
        "22P02",
        'invalid input syntax for type integer: "a"',
        LITERAL[query],
    )


# `transformSetOperationTree` coerces each column in turn, so the first
# column's literal is read before the second column's types are unified.
FIRST_COLUMN = {
    "select 'a', 1 union select 1, 'x'::text": "8",
    "explain select 'a', 1 union select 1, 'x'::text": "16",
    "select 1, 1 union select 'a', 'x'::text": "26",
}


@pytest.mark.backlog_fixed("RP-1357")
@pytest.mark.parametrize("query", list(FIRST_COLUMN))
def test_set_op_literal_read_before_later_mismatch(dsn: str, query: str) -> None:
    """The second column's 42804 was reported before the first column's
    literal was read; the literal's 22P02 comes first."""
    assert answer(dsn, query) == (
        "22P02",
        'invalid input syntax for type integer: "a"',
        FIRST_COLUMN[query],
    )


@pytest.mark.backlog_fixed("RP-1216")
def test_set_op_readable_literal_still_explains(dsn: str) -> None:
    """A literal the common type reads is no error at analysis."""
    assert answer(dsn, "explain select '5' union select 1") == "EXPLAIN"


# `DefineRule` opens the relation by name (`RangeVarGetRelid`) before
# anything else, an ON SELECT rule's `_RETURN` name included.
MISSING_RULE_RELATION = [
    "create rule r1089 as on insert to nosuch1089 do instead nothing",
    "create rule r1089 as on insert to nosuch1089 where new.x > 0 do instead nothing",
    'create rule "_RETURN" as on select to nosuch1089 do instead select 1',
]


@pytest.mark.backlog_fixed("RP-1217")
@pytest.mark.parametrize("query", MISSING_RULE_RELATION)
def test_create_rule_missing_relation_unpositioned(dsn: str, query: str) -> None:
    """`DefineRule` opens the relation by name: the 42P01 had a position
    (the relation's name); it has none."""
    assert answer(dsn, query) == (
        "42P01",
        'relation "nosuch1089" does not exist',
        None,
    )
