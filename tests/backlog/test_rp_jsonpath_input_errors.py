"""A jsonpath literal's input errors (found working RP-1123, 2026-11-28).

PostgreSQL reads an untyped literal a jsonpath (or jsonb) cast, parameter
or operand takes while it parses the statement, under the literal's parser
error position, and puts the reason for an unrecognized `like_regex` flag
in DETAIL. Measured on PostgreSQL 15.20; every statement is VALUES-only or
a bare expression.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> str:
    return _dsn(rust_pg) + " dbname=postgres"


def answer(dsn: str, query: str) -> Any:
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            cur = c.execute(query)
        except psycopg.Error as e:
            return (
                e.sqlstate,
                e.diag.message_primary,
                e.diag.message_detail,
                e.diag.statement_position,
            )
        return cur.fetchall() if cur.description else None


INPUT_ERRORS = {
    """select '$ ? (@ like_regex "a" flag "z")'::jsonpath""": (
        "42601",
        "invalid input syntax for type jsonpath",
        'Unrecognized flag character "z" in LIKE_REGEX predicate.',
        "8",
    ),
    "select '$ ?? x'::jsonpath": (
        "42601",
        'syntax error at or near "?" of jsonpath input',
        None,
        "8",
    ),
    """select '$ ? (@ like_regex "(")'::jsonpath""": (
        "2201B",
        "invalid regular expression: parentheses () not balanced",
        None,
        "8",
    ),
}


@pytest.mark.backlog_fixed("RP-1236")
@pytest.mark.parametrize("query", list(INPUT_ERRORS))
def test_jsonpath_input_error(query: str, dsn: str) -> None:
    """Had no position, and the flag's reason was in the message."""
    assert answer(dsn, query) == INPUT_ERRORS[query]


SYNTAX = 'syntax error at or near "?" of jsonpath input'
FLAG = 'Unrecognized flag character "z" in LIKE_REGEX predicate.'

# An untyped literal a jsonpath parameter or operand takes, and the cast
# forms; a literal read as text first is cast at execution, with no
# position.
ARGUMENT_ERRORS = {
    "select 1, jsonb_path_query('{}', '$ ?? x')": ("42601", SYNTAX, None, "34"),
    "select 1, jsonb_path_exists('{}', '$ ?? x', '{}')": ("42601", SYNTAX, None, "35"),
    "select 1, jsonb_path_query(jsonb '{}', path => '$ ?? x')": (
        "42601",
        SYNTAX,
        None,
        "48",
    ),
    "select * from jsonb_path_query('{}', '$ ?? x')": ("42601", SYNTAX, None, "38"),
    "select 1, '{}'::jsonb @? '$ ?? x'": ("42601", SYNTAX, None, "26"),
    "select 1, '{}'::jsonb @@ '$ ?? x'": ("42601", SYNTAX, None, "26"),
    "select 1 from (values (1)) s(k) where '{}'::jsonb @? '$ ?? x'": (
        "42601",
        SYNTAX,
        None,
        "54",
    ),
    """select 1, jsonb_path_exists('{}', '$ ? (@ like_regex "a" flag "z")')""": (
        "42601",
        "invalid input syntax for type jsonpath",
        FLAG,
        "35",
    ),
    """select 1, '{}'::jsonb @? '$ ? (@ like_regex "(")'""": (
        "2201B",
        "invalid regular expression: parentheses () not balanced",
        None,
        "26",
    ),
    "select 1, jsonpath '$ ?? x'": ("42601", SYNTAX, None, "20"),
    "select 1, cast('$ ?? x' as jsonpath)": ("42601", SYNTAX, None, "16"),
    """select 1, '{"$ ?? x"}'::jsonpath[]""": ("42601", SYNTAX, None, "11"),
    "select 1, '$ ?? x'::text::jsonpath": ("42601", SYNTAX, None, None),
    "select 1, jsonb_path_query('{}', '$ ?? x'::text::jsonpath)": (
        "42601",
        SYNTAX,
        None,
        None,
    ),
}


@pytest.mark.backlog_fixed("RP-1236")
@pytest.mark.parametrize("query", list(ARGUMENT_ERRORS))
def test_jsonpath_argument_input_error(query: str, dsn: str) -> None:
    """A path literal's error had no position wherever it was read."""
    assert answer(dsn, query) == ARGUMENT_ERRORS[query]


XQUERY_X = 'XQuery "x" flag (expanded regular expressions) is not implemented'

FLAGS = {
    """select '$ ? (@ like_regex "a" flag "x")'::jsonpath""": ("0A000", XQUERY_X, None, "8"),
    """select '$ ? (@ like_regex "a" flag "ix")'::jsonpath""": ("0A000", XQUERY_X, None, "8"),
    # Every flag is read before any is acted on: `z` is refused, not `x`.
    """select '$ ? (@ like_regex "a" flag "xz")'::jsonpath""": (
        "42601",
        "invalid input syntax for type jsonpath",
        FLAG,
        "8",
    ),
    # With `q`, `x` is ignored (`jspConvertRegexFlags`).
    """select '$ ? (@ like_regex "a" flag "xq")'::jsonpath::text""": [
        ('$?(@ like_regex "a" flag "xq")',)
    ],
}


@pytest.mark.backlog_fixed("RP-1811")
@pytest.mark.parametrize("query", list(FLAGS))
def test_xquery_x_flag_is_refused(query: str, dsn: str) -> None:
    """`flag "x"` was accepted; PostgreSQL refuses it with 0A000."""
    assert answer(dsn, query) == FLAGS[query]


JSON = "invalid input syntax for type json"

# A jsonb argument's text is read by `jsonb_in`: no value in the message,
# the token in DETAIL, and the literal's position.
JSON_ARGUMENTS = {
    "select 1, jsonb_path_query('x', '$')": (JSON, 'Token "x" is invalid.', "28"),
    "select 1, jsonb_path_query('{}', '$', 'x')": (JSON, 'Token "x" is invalid.', "39"),
    "select 1, '$.a' @? '$'": (JSON, 'Token "$" is invalid.', "11"),
    "select 1 from (values (1)) s(k) where '{}'::jsonb @> 'x'": (
        JSON,
        'Token "x" is invalid.',
        "54",
    ),
}


@pytest.mark.backlog_fixed("RP-1812")
@pytest.mark.parametrize("query", list(JSON_ARGUMENTS))
def test_jsonb_argument_input_error(query: str, dsn: str) -> None:
    """The message quoted the value, with no DETAIL, and an operand's had
    no position."""
    got = answer(dsn, query)
    assert (got[0], *got[1:]) == ("22P02", *JSON_ARGUMENTS[query])


# `jsonpath_yyerror`: the scanner's own message, then `at or near` the
# text of the token the scanner was on (or `at end of jsonpath input`), with
# no `syntax error, ` before it; a numeric literal `numeric_in` cannot hold
# is its 22003.
SCANNER = {
    "select '1a'::jsonpath": (
        "42601",
        'trailing junk after numeric literal at or near "1a" of jsonpath input',
    ),
    """select '$."\\u12"'::jsonpath""": (
        "42601",
        'invalid unicode sequence at or near "\\u12" of jsonpath input',
    ),
    """select '$.a."b'::jsonpath""": (
        "42601",
        "unexpected end of quoted string at end of jsonpath input",
    ),
    "select 'strict lax $'::jsonpath": (
        "42601",
        'syntax error at or near " " of jsonpath input',
    ),
    "select 'x'::jsonpath": ("42601", "syntax error at end of jsonpath input"),
    "select '$.a[1.5e999999]'::jsonpath": ("22003", "value overflows numeric format"),
}


@pytest.mark.backlog_fixed("RP-1808")
@pytest.mark.parametrize("query", list(SCANNER))
def test_jsonpath_scanner_error_text(query: str, dsn: str) -> None:
    """`syntax error, ` came before the scanner's message, and the token was the
    whole input (or the word before a blank)."""
    got = answer(dsn, query)
    assert got[:2] == SCANNER[query]


@pytest.mark.backlog_fixed("RP-1809")
def test_jsonpath_has_no_equality_operator(dsn: str) -> None:
    """`jsonpath = unknown` compared as text; PostgreSQL has no `=`
    for jsonpath."""
    assert answer(dsn, "select '$.a'::jsonpath = '$.b'") == (
        "42883",
        "operator does not exist: jsonpath = unknown",
        None,
        "24",
    )


# `coerce_type` reads an untyped literal with its target's input function
# while the statement is parsed, so a literal no row reaches is still read.
UNREACHED = {
    "select 'x'::int from (values (1)) s(k) where false": (
        "22P02",
        'invalid input syntax for type integer: "x"',
        None,
        "8",
    ),
    "select k + 'x' from (values (1)) s(k) where false": (
        "22P02",
        'invalid input syntax for type integer: "x"',
        None,
        "12",
    ),
    "select '$ ?? x'::jsonpath from (values (1)) s(k) where false": (
        "42601",
        SYNTAX,
        None,
        "8",
    ),
    "select '{}'::jsonb @? '$ ?? x' from (values (1)) s(k) where false": (
        "42601",
        SYNTAX,
        None,
        "23",
    ),
}


@pytest.mark.backlog_fixed("RP-1810")
@pytest.mark.parametrize("query", list(UNREACHED))
def test_untyped_literal_is_read_while_parsing(query: str, dsn: str) -> None:
    """A literal no row reached was never read here, so its error was
    missing; it is read as parse analysis reads it now."""
    assert answer(dsn, query) == UNREACHED[query]
