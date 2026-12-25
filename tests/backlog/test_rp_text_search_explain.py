"""EXPLAIN of a text-search constant and operator (RP-1781).

A tsquery or tsvector constant prints as its type's output, quoted again
(`get_const_expr` over the folded Const: `'a'::tsquery` is
`'''a'''::tsquery`). The text-search operators resolve as PostgreSQL 15's
`pg_operator` has them (`@@`, `@@@`, `@>`, `<@`, `&&`, `||`, `<->`, and
`text @@ text`), an untyped literal taking the type of the one candidate
the other operand leaves (`oper_select_candidate`). A type with its own
`T || T` keeps its type beside an untyped literal (`binary_oper_exact`):
`tsvector || 'x'` is a tsvector, not the text `textanycat` would make.

Every plan and answer was measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s objects
(2026-12-24). The plans are compared costs off: these operators'
estimators (`tsmatchsel`, `matchingsel`) are not modelled here.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1781_text_search"

_SETUP = [
    "create table w (c text, n int, v varchar)",
    "insert into w select 'a b c' || g, g, 'a b' from generate_series(1, 1000) g",
    "analyze w",
    "create view wv as select c from w where c::tsvector @@ 'a & b:*'::tsquery"
    " and c::tsvector <> 'b a a:1'::tsvector",
]


@pytest.fixture(scope="module")
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    dsn = _dsn(rust_pg)
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")
        admin.execute(f"create database {_DB}")
    with psycopg.connect(f"{dsn} dbname={_DB}", autocommit=True) as c:
        for s in _SETUP:
            c.execute(s)
        yield c


PRINTED = [
    (
        "select * from w where c::tsquery = 'a'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsquery = '''a'''::tsquery)",
        ],
    ),
    (
        "select * from w where c::tsvector @@ 'a & !b'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsvector @@ '''a'' & !''b'''::tsquery)",
        ],
    ),
    (
        "select * from w where c::tsvector @@ 'a <-> b:A'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsvector @@ '''a'' <-> ''b'':A'::tsquery)",
        ],
    ),
    (
        "select * from w where c::tsvector = 'b  a   a:3'::tsvector",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsvector = '''a'':3 ''b'''::tsvector)",
        ],
    ),
    (
        "select * from w where c::tsvector = ''::tsvector",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsvector = ''::tsvector)",
        ],
    ),
    (
        "select * from w where c::tsvector @@ 'it''s'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsvector @@ '''it''''s'''::tsquery)",
        ],
    ),
    (
        "select * from w where c::tsvector @@ to_tsquery('a & b')",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsvector @@ to_tsquery('a & b'::text))",
        ],
    ),
    (
        "select * from w where c::tsquery @> 'a'",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsquery @> '''a'''::tsquery)",
        ],
    ),
    (
        "select * from w where c::tsquery <@ 'a & b'",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsquery <@ '''a'' & ''b'''::tsquery)",
        ],
    ),
    (
        "select * from w where 'a b' @@ c::tsquery",
        [
            "Seq Scan on w",
            "  Filter: ('a b'::text @@ (c)::tsquery)",
        ],
    ),
    (
        "select * from w where c @@ 'a'",
        [
            "Seq Scan on w",
            "  Filter: (c @@ 'a'::text)",
        ],
    ),
    (
        "select * from w where c @@ 'a'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: (c @@ '''a'''::tsquery)",
        ],
    ),
    (
        "select * from w where v @@ 'a'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: ((v)::text @@ '''a'''::tsquery)",
        ],
    ),
    (
        "select * from w where c::tsvector @@@ 'a'",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsvector @@@ '''a'''::tsquery)",
        ],
    ),
    (
        "select * from w where c::tsquery @@ 'a b'",
        [
            "Seq Scan on w",
            "  Filter: ((c)::tsquery @@ '''a'' ''b'''::tsvector)",
        ],
    ),
    (
        "select * from w where (c::tsquery && 'b') = 'a & b'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: (((c)::tsquery && '''b'''::tsquery) = '''a'' & ''b'''::tsquery)",
        ],
    ),
    (
        "select * from w where (c::tsquery <-> 'b') = 'a'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: (((c)::tsquery <-> '''b'''::tsquery) = '''a'''::tsquery)",
        ],
    ),
    (
        "select * from w where (c::tsvector || 'x') = 'a'::tsvector",
        [
            "Seq Scan on w",
            "  Filter: (((c)::tsvector || '''x'''::tsvector) = '''a'''::tsvector)",
        ],
    ),
    (
        "select * from w where (!! c::tsquery) = 'a'::tsquery",
        [
            "Seq Scan on w",
            "  Filter: ((!! (c)::tsquery) = '''a'''::tsquery)",
        ],
    ),
]

VERBOSE = [
    (
        "select 'a & b'::tsquery, 'it''s'::tsvector from w",
        [
            "Seq Scan on public.w",
            "  Output: '''a'' & ''b'''::tsquery, '''it''''s'''::tsvector",
        ],
    ),
    (
        "select c::tsvector || 'x' from w",
        [
            "Seq Scan on public.w",
            "  Output: ((c)::tsvector || '''x'''::tsvector)",
        ],
    ),
    (
        "select c::tsvector @@ 'a'::tsquery from w",
        [
            "Seq Scan on public.w",
            "  Output: ((c)::tsvector @@ '''a'''::tsquery)",
        ],
    ),
]

VALUES = [
    ("select count(*) from w where c::tsvector @@ 'a & !c1'::tsquery", [(999,)]),
    ("select count(*) from w where c @@ 'c5'", [(1,)]),
    ("select count(*) from w where v @@ 'a & b'::tsquery", [(0,)]),
    (
        "select 'a b' @@ 'a'::tsquery, 'a b'::text @@ 'b & !a'::tsquery, 'a b'::tsvector @@@ 'a'",
        [(False, True, True)],
    ),
    (
        "select 'a & b'::tsquery @> 'a', 'a'::tsquery <@ 'a & b', "
        "('a'::tsquery <-> 'b')::text, (!! 'a'::tsquery)::text",
        [(True, True, "'a' <-> 'b'", "!'a'")],
    ),
    (
        "select (c::tsvector || 'x') = 'a'::tsvector, pg_typeof(c::tsvector || 'x')::text, "
        "(c::tsvector || 'x')::text from w where n = 1",
        [(False, "tsvector", "'a' 'b' 'c1' 'x'")],
    ),
    (
        "select pg_typeof('{\"a\":1}'::jsonb || '{\"b\":2}')::text, "
        '(\'{"a":1}\'::jsonb || \'{"b":2}\') = \'{"a":1,"b":2}\'::jsonb',
        [("jsonb", True)],
    ),
    (
        "select pg_typeof('\\x01'::bytea || '\\x02')::text, ('\\x01'::bytea || '\\x02')::text",
        [("bytea", "\\x0102")],
    ),
    (
        "select pg_typeof('a'::tsquery || 'b')::text, ('a'::tsquery || 'b')::text, "
        "('a'::tsquery && 'b')::text",
        [("tsquery", "'a' | 'b'", "'a' & 'b'")],
    ),
    (
        "select pg_typeof('x' || 'y'::tsvector)::text, ('x' || 'y'::tsvector)::text",
        [("tsvector", "'x' 'y'")],
    ),
    (
        "select pg_get_viewdef('wv'::regclass)",
        [
            (
                " SELECT w.c\n   FROM w\n  WHERE (((w.c)::tsvector @@ '''a'' & ''b'':*'::tsquery)"
                " AND ((w.c)::tsvector <> '''a'':1 ''b'''::tsvector));",
            )
        ],
    ),
    # `@@@` has no text candidate: an untyped document is the tsvector
    # its one candidate over a tsquery takes, read as a vector, not
    # parsed by `to_tsvector` (whose stop words drop `a`).
    (
        "select 'a b' @@@ 'a'::tsquery, 'cat'::tsquery @@@ 'cat dog', 'a b' @@ 'a'::tsquery",
        [(True, True, False)],
    ),
]

#: `@@@` takes no text (`pg_operator` has it over tsvector and tsquery
#: alone): 42883, as on PostgreSQL 15.20.
REFUSED = [
    (
        "select 'a b'::text @@@ 'a'::tsquery",
        ("err", "42883", "operator does not exist: text @@@ tsquery"),
    ),
    (
        "select 'a b'::text @@@ 'a'::text",
        ("err", "42883", "operator does not exist: text @@@ text"),
    ),
]


@pytest.mark.backlog_fixed("RP-1781")
@pytest.mark.parametrize("query, expected", PRINTED)
def test_explain_prints_a_text_search_constant(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs off."""
    answer = pg_answer(conn, f"explain (costs off) {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1781")
@pytest.mark.parametrize("query, expected", VERBOSE)
def test_explain_verbose_prints_a_text_search_constant(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's VERBOSE plan."""
    answer = pg_answer(conn, f"explain (verbose, costs off) {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1781")
@pytest.mark.parametrize("query, expected", VALUES)
def test_a_text_search_operators_answer(
    query: str, expected: list[tuple], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's answer: the operator each shape resolves to, and
    its result type (`tsvector || 'x'` was refused as `text = tsvector`)."""
    assert pg_answer(conn, query) == ("ok", expected)


@pytest.mark.backlog_fixed("RP-1781")
@pytest.mark.parametrize("query, expected", REFUSED)
def test_a_text_search_operator_is_refused_over_text(
    query: str, expected: tuple, conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's 42883: no `@@@` takes text."""
    assert pg_answer(conn, query) == expected
