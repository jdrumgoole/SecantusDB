"""A row compared within a compared row (RP-1961).

`make_row_comparison_op` resolves each pair of a row comparison with
`make_op`, so a pair that is itself two rows is one `record_eq` /
`record_cmp`, never expanded into its columns again: `((a, b), a) = ((3,
'x'), 3)` is `(ROW(a, b) = '(3,x)'::record) AND (a = 3)`. A row of
constants is the record Const `eval_const_expressions` folds it to, printed
by `record_out` (`'(1,"x y")'::record`, `'(,"")'::record`), and a row that
reads the relation prints as `ROW(a, 'x')`. Its comparison is priced an
operator a pair (`cost_qual_eval_walker`), and joins the equivalence
classes of `record_ops`: two record constants in one class are compared at
planning time, a `false` gate when unequal (`One-Time Filter: false`) and
`record_eq`'s own error when a field pair cannot be compared. At execution
the inner `record_eq` checks every field pair it reaches (42804 for two
types, 42883 for `unknown`) and takes two NULL fields as equal.

Only a plan folds: a stored expression keeps the row as parse analysis
left it (`pg_get_viewdef` prints `ROW(3, 'x')`). A row cast to a composite
prints its type after it, `ROW(e.a, e.b)::w2`, each untyped literal coerced
to its field's type (`coerce_record_to_complex`: `ROW(1, 'x'::text)::w2`),
and folds in a plan to that type's Const, `'(1,x)'::w2`.

Every plan and answer was measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s objects
(2026-12-24).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1961_row_record"

_SETUP = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
    "create type w2 as (a int, b text)",
    "create view vrow as select * from e where ((a, b), a) = ((3, 'x'), 3)"
    " and row(1, 'y') = row(a, b)",
    "create view vw2 as select row(a, b)::w2 as r, row(1, 'x')::w2 as k from e"
    " where (a, b)::w2 = row(3, 'x')::w2",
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


PLANS = [
    (
        "select * from e where ((a, b), a) = ((3, 'x'), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((ROW(a, b) = '(3,x)'::record) AND (a = 3))",
        ],
    ),
    (
        "select * from e where ((a, b), a) <> ((3, 'x'), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1000 width=7)",
            "  Filter: ((ROW(a, b) <> '(3,x)'::record) OR (a <> 3))",
        ],
    ),
    (
        "select * from e where (a, b) = (3, 'x')",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((a = 3) AND (b = 'x'::text))",
        ],
    ),
    (
        "select * from e where ((a, b), a) = ((3, b), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((ROW(a, b) = ROW(3, b)) AND (a = 3))",
        ],
    ),
    (
        "select * from e where ((a, b), (a, b)) = ((3, 'x'), (4, 'y'))",
        [
            "Result  (cost=0.00..17.50 rows=1 width=7)",
            "  One-Time Filter: false",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (ROW(a, b) = '(3,x)'::record)",
        ],
    ),
    (
        "select * from e where ((a, b)) = ((3, 'x'))",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((a = 3) AND (b = 'x'::text))",
        ],
    ),
    (
        "select * from e where row(row(a, b), a) = row(row(3, 'v3'), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((ROW(a, b) = '(3,v3)'::record) AND (a = 3))",
        ],
    ),
    (
        "select * from e where ((a, b), a) < ((3, 'x'), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "  Filter: (ROW(ROW(a, b), a) < ROW('(3,x)'::record, 3))",
        ],
    ),
    (
        "(verbose, costs off) select ((a, b), a) = ((3, 'x'), 3) from e",
        ["Seq Scan on public.e", "  Output: ((ROW(a, b) = '(3,x)'::record) AND (a = 3))"],
    ),
    (
        "select * from e where (a, b) = (3, 'x') and ((a, b), 1) = ((3, 'v3'), 1)",
        [
            "Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "  Filter: ((a = 3) AND (b = 'x'::text) AND (ROW(a, b) = '(3,v3)'::record))",
        ],
    ),
    (
        "(verbose, costs off) select row(1, 2), row(a, b), (a, 'x') from e",
        ["Seq Scan on public.e", "  Output: '(1,2)'::record, ROW(a, b), ROW(a, 'x')"],
    ),
    (
        "(verbose, costs off) select row(1, 'x y'), row(null::int, ''), row(1.5, "
        "'a\"b', 'c,d', 'e\\f') from e",
        [
            "Seq Scan on public.e",
            "  Output: '(1,\"x y\")'::record, '(,\"\")'::record, "
            '\'(1.5,"a""b","c,d","e\\\\f")\'::record',
        ],
    ),
    (
        "select * from e where ((a, b), a) = ((3, 'x y'), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((ROW(a, b) = '(3,\"x y\")'::record) AND (a = 3))",
        ],
    ),
    (
        "select * from e where ((a, b), a) = ((null::int, ''), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((ROW(a, b) = '(,\"\")'::record) AND (a = 3))",
        ],
    ),
    (
        "select * from e where ((a, b), a) = ((3::bigint, 'x'::text), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((ROW(a, b) = '(3,x)'::record) AND (a = 3))",
        ],
    ),
    (
        "select * from e where ((a + 1, b), a) = ((3, 'x'), 3)",
        [
            "Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "  Filter: ((a = 3) AND (ROW((a + 1), b) = '(3,x)'::record))",
        ],
    ),
    (
        "select * from e where ((a, (b, a)), a) = ((3, ('x', 4)), 3)",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((ROW(a, ROW(b, a)) = '(3,\"(x,4)\")'::record) AND (a = 3))",
        ],
    ),
    (
        "select * from e where ((a, b), a) in (((3, 'x'), 3), ((4, 'y'), 4))",
        [
            "Seq Scan on e  (cost=0.00..25.00 rows=1 width=7)",
            "  Filter: (((ROW(a, b) = '(3,x)'::record) AND (a = 3)) OR ((ROW(a, b) = "
            "'(4,y)'::record) AND (a = 4)))",
        ],
    ),
    (
        "select * from e where (a, (b, a)) = (3, ('x', 4))",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((a = 3) AND (ROW(b, a) = '(x,4)'::record))",
        ],
    ),
    (
        "select * from e where row(a, b) = row(3, 'x') and a = 3",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((a = 3) AND (b = 'x'::text))",
        ],
    ),
    (
        "select * from e where ((a, b), 1) = ((3, 'x'), 1) and ((a, b), 1) = ((3, 'x'), 1)",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=5 width=7)",
            "  Filter: (ROW(a, b) = '(3,x)'::record)",
        ],
    ),
    (
        "select * from e where ((a, b), 1) = ((3, 'x'::text), 1) and ((a, b), 1) = ((3, "
        "'y'::text), 1)",
        [
            "Result  (cost=0.00..17.50 rows=1 width=7)",
            "  One-Time Filter: false",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (ROW(a, b) = '(3,x)'::record)",
        ],
    ),
    (
        "select * from e where ((a, b), 1) = ((3, 'x'::text), 1) and ((a, b), 1) = ((4, "
        "'x'::text), 1)",
        [
            "Result  (cost=0.00..17.50 rows=1 width=7)",
            "  One-Time Filter: false",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (ROW(a, b) = '(3,x)'::record)",
        ],
    ),
    (
        "(verbose, costs off) select row(1, 'x')::w2 from e",
        ["Seq Scan on public.e", "  Output: '(1,x)'::w2"],
    ),
    (
        "(verbose, costs off) select * from e where (a, b)::w2 = row(3, 'x')::w2",
        ["Seq Scan on public.e", "  Output: a, b", "  Filter: (ROW(e.a, e.b)::w2 = '(3,x)'::w2)"],
    ),
    (
        "(verbose, costs off) select * from e where ((a, b), a) = ((3, 'x'), 3)",
        [
            "Seq Scan on public.e",
            "  Output: a, b",
            "  Filter: ((ROW(e.a, e.b) = '(3,x)'::record) AND (e.a = 3))",
        ],
    ),
]

ANSWERS = [
    (
        "select count(*) from e where ((a, b), a) = ((3, 'v3'), 3)",
        (
            "err",
            "42804",
            "cannot compare dissimilar column types text and unknown at record column 2",
        ),
    ),
    (
        "select count(*) from e where ((a, b), a) <> ((3, 'v3'), 3)",
        (
            "err",
            "42804",
            "cannot compare dissimilar column types text and unknown at record column 2",
        ),
    ),
    (
        "select ((null::int, 'x'), 1) = ((3, 'x'), 1), ((null::int, 'x'), 1) = "
        "((null::int, 'x'), 1), (null::int, 'x') = (null::int, 'x')",
        ("err", "42883", "could not identify an equality operator for type unknown"),
    ),
    ("select count(*) from e where ((a, b), a) = ((3, 'v3'::text), 3)", ("ok", [(1,)])),
    ("select count(*) from e where ((a, b), a) <> ((3, 'v3'::text), 3)", ("ok", [(999,)])),
    ("select ((null::int, 'x'::text), 1) = ((3, 'x'::text), 1)", ("ok", [(False,)])),
    ("select ((null::int, 'x'::text), 1) = ((null::int, 'x'::text), 1)", ("ok", [(True,)])),
    ("select ((null::int, 'x'::text), 1) <> ((null::int, 'x'::text), 1)", ("ok", [(False,)])),
    (
        "select ((1, 'x'::text), 1) = ((1::bigint, 'x'::text), 1)",
        (
            "err",
            "42804",
            "cannot compare dissimilar column types integer and bigint at record column 1",
        ),
    ),
    (
        "select ((1, 'x'::varchar), 1) = ((1, 'x'::text), 1)",
        (
            "err",
            "42804",
            "cannot compare dissimilar column types character varying and text at record column 2",
        ),
    ),
    (
        "select ((1, 'x'::text), 1) = ((1, 'x'::text, 2), 1)",
        ("err", "42804", "cannot compare record types with different numbers of columns"),
    ),
    ("select row(1, 'x'::text) = row(1, 'x'::text)", ("ok", [(True,)])),
    ("select (row(1, 'x'::text), 2) = (row(1, 'x'::text), 2)", ("ok", [(True,)])),
    ("select count(*) from e where ((a, b), a) < ((3, 'v3'::text), 3)", ("ok", [(2,)])),
    ("select ((1, null::text), 1) < ((1, 'x'::text), 1)", ("ok", [(False,)])),
    (
        "select ((a, b), a) = ((3, 'v3'::text), 3) from e where a in (3, 4) order by a",
        ("ok", [(True,), (False,)]),
    ),
    (
        "explain select * from e where ((a, b), 1) = ((3, 'x'), 1) and ((a, b), 1) = ((3, 'y'), 1)",
        ("err", "42883", "could not identify an equality operator for type unknown"),
    ),
    (
        "explain select * from e where ((b, a), 1) = (('x', 3), 1) and ((b, a), 1) = (('y', 4), 1)",
        ("err", "42883", "could not identify an equality operator for type unknown"),
    ),
    (
        "select count(*) from e where ((a, b), 1) = ((3, 'x'), 1) and ((a, b), 1) = ((3, 'y'), 1)",
        ("err", "42883", "could not identify an equality operator for type unknown"),
    ),
    (
        "select count(*) from e where ((a, b), 1) = ((3, 'x'), 1) and ((a, b), 1) = ((4, 'y'), 1)",
        ("ok", [(0,)]),
    ),
    (
        "select count(*) from e where ((a, b), 1) = ((3, 'v3'::text), 1) and ((a, b), 1) "
        "= ((3, 'v3'::text), 1)",
        ("ok", [(1,)]),
    ),
    (
        "select pg_get_viewdef('vrow')",
        (
            "ok",
            [
                (
                    " SELECT e.a,\n    e.b\n   FROM e\n  WHERE (((ROW(e.a, e.b) = ROW(3, "
                    "'x')) AND (e.a = 3)) AND ((1 = e.a) AND ('y'::text = e.b)));",
                )
            ],
        ),
    ),
    (
        "select pg_get_viewdef('vw2')",
        (
            "ok",
            [
                (
                    " SELECT ROW(e.a, e.b)::w2 AS r,\n    ROW(1, 'x'::text)::w2 AS k\n   "
                    "FROM e\n  WHERE (ROW(e.a, e.b)::w2 = ROW(3, 'x'::text)::w2);",
                )
            ],
        ),
    ),
    ("select * from vw2", ("ok", [])),
    ("select row(1, 'x')::w2, (row(1, 'x')::w2).b", ("ok", [("(1,x)", "x")])),
]


@pytest.mark.backlog_fixed("RP-1961")
@pytest.mark.parametrize("query, expected", PLANS)
def test_explain_compares_an_inner_row_as_a_record(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1961")
@pytest.mark.parametrize("query, expected", ANSWERS)
def test_an_inner_row_compares_by_record_eq(
    query: str, expected: tuple, conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's answer, or its error."""
    assert pg_answer(conn, query) == expected
