"""What working RP-1293 (an error at an operator expression placed at the
operator) found while probing the other errors that take their position
from an expression. Each is a type or reference check PostgreSQL makes in
parse analysis, before any row is read, that the Rust server makes late or
not at all:

- an INSERT or UPDATE assigning a boolean or text expression to an
  `int` column is accepted, and a boolean is written as 0 / 1;
- a LIMIT / OFFSET that references a column, or is not of a type that
  coerces to bigint, is refused with the wrong error;
- `select_common_type` (VALUES rows, ARRAY elements) is not refused before
  the values are computed;
- a CASE/WHEN condition that is not boolean is accepted;
- `integer = text` in an IN list, a row comparison and `= ANY(array)` is
  not refused as an undefined operator.

Measured on PostgreSQL 15.20 (the shared reference on port 5415), with
`pt` empty and with one row: PostgreSQL's answer is the same either way.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    base = _dsn(rust_pg)
    with psycopg.connect(base + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp1293")
        c.execute("create database rp1293")
    with psycopg.connect(base + " dbname=rp1293", autocommit=True) as c:
        c.execute("create table pt (a int, b int, t text, arr int[])")
        c.execute("insert into pt values (1, 2, 'q', '{1}')")
    yield base + " dbname=rp1293"


def _answer(dsn: str, query: str) -> object:
    """The rows, or the error's SQLSTATE and position. A statement that
    writes runs in a transaction rolled back after it, so it leaves `pt`
    as it was."""
    with psycopg.connect(dsn) as c:
        try:
            cur = c.execute(query)
            return [tuple(r) for r in cur.fetchall()] if cur.description else "ok"
        except psycopg.Error as e:
            return ("error", e.sqlstate, e.diag.statement_position)
        finally:
            c.rollback()


@pytest.mark.backlog("RP-1839")
@pytest.mark.parametrize(
    ("query", "position"),
    [
        ("update pt set a = 1 > 0", "19"),
        ("insert into pt (a) values (1 > 0)", "28"),
        ("update pt set a = t || 'x'", "19"),
        ("update pt set (a, b) = (1, t || 'x')", "28"),
    ],
)
def test_an_assignment_of_a_mistyped_expression_is_refused(
    query: str, position: str, dsn: str
) -> None:
    """PostgreSQL refuses each as 42804 ("column "a" is of type integer but
    expression is of type boolean") at the column it assigns (at the value,
    for an INSERT), before any row is read. Here the boolean is written as 0 / 1, and the text is
    tried as an integer row by row (22P02)."""
    assert _answer(dsn, query) == ("error", "42804", position)


@pytest.mark.backlog("RP-1840")
@pytest.mark.parametrize(
    ("query", "sqlstate", "position"),
    [
        ("select * from pt limit a+1", "42P10", "24"),
        ("select * from pt limit 1 offset 'x' || 'y'", "42804", "33"),
        ("select * from pt limit 1 offset 'x'::text", "42804", "33"),
    ],
)
def test_a_limit_with_a_variable_or_a_text_argument_is_refused(
    query: str, sqlstate: str, position: str, dsn: str
) -> None:
    """PostgreSQL refuses a LIMIT that references a column as 42P10
    ("argument of LIMIT must not contain variables") and an OFFSET of type
    text as 42804 ("argument of OFFSET must be type bigint, not type
    text"), each at the argument (`transformLimitClause`). Here they are
    0A000 "ColumnRef is not supported yet" and 22P02 with no position."""
    assert _answer(dsn, query) == ("error", sqlstate, position)


@pytest.mark.backlog("RP-1841")
@pytest.mark.parametrize(
    ("query", "position"),
    [
        ("values (1), (1 + 1.5), ('a' || 'b')", "25"),
        ("select array[a, t || 'x'] from pt", "17"),
    ],
)
def test_values_and_array_of_unmatched_types_are_refused(
    query: str, position: str, dsn: str
) -> None:
    """`select_common_type` refuses numeric beside text as 42804 ("VALUES
    types numeric and text cannot be matched", "ARRAY types integer and
    text cannot be matched") at the first expression that does not match.
    Here the text is cast to the other type as each row is computed: 22P02,
    or no error at all over an empty table."""
    assert _answer(dsn, query) == ("error", "42804", position)


@pytest.mark.backlog("RP-1842")
def test_a_case_when_condition_that_is_not_boolean_is_refused(dsn: str) -> None:
    """PostgreSQL refuses `case when a then 1 end` over an `int` column as
    42804 ("argument of CASE/WHEN must be type boolean, not type integer")
    at the condition. Here it returns a NULL per row."""
    assert _answer(dsn, "select case when a then 1 end from pt") == ("error", "42804", "18")


@pytest.mark.backlog("RP-1843")
@pytest.mark.parametrize(
    ("query", "position"),
    [
        ("select row(1,2) = row(1, 'x'||1)", "17"),
        ("select * from pt where a in (1, 'x' || 'y')", "26"),
        ("select * from pt where a = any(array['x'||'y'])", "26"),
    ],
)
def test_integer_equals_text_is_an_undefined_operator(query: str, position: str, dsn: str) -> None:
    """PostgreSQL has no `integer = text` operator: each is 42883
    ("operator does not exist: integer = text") at the operator. Here the
    row comparison is 0A000, the IN list casts the text to integer (22P02),
    and `= ANY` compares and returns no row."""
    assert _answer(dsn, query) == ("error", "42883", position)
