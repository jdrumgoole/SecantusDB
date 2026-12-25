"""RP-1313's other paths, and the gap tests of divergences found while
working it (a `char(n)` range bound estimated from its constant as
written).

Every expected plan was measured on a fresh private PostgreSQL 15.20
cluster in C.UTF-8 (2026-12-01), over 2,000 analysed rows.
"""

from __future__ import annotations

import datetime
import decimal
import uuid
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_found_rp1070 import _explain

_ROWS = "insert into {t} select 'x'||i, i from generate_series(1, 2000) i"
_CHAR = ["create table {t} (c char(5), b int)", _ROWS]
_UNSIZED = ["create table {t} (d bpchar, b int)", _ROWS]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.mark.backlog_fixed("RP-1313")
@pytest.mark.parametrize(
    ("where", "top"),
    [
        ("c >= 'x19'", "(cost=0.00..36.00 rows=981 width=4)"),
        ("c > 'x19  '", "(cost=0.00..36.00 rows=981 width=4)"),
        ("c < 'x19  '", "(cost=0.00..36.00 rows=1018 width=4)"),
        ("'x19  ' <= c", "(cost=0.00..36.00 rows=982 width=4)"),
        ("not (c < 'x19  ')", "(cost=0.00..36.00 rows=982 width=4)"),
        ("c >= 'x19  ' or b < 5", "(cost=0.00..41.00 rows=984 width=4)"),
        ("c between 'x15 ' and 'x19  '", "(cost=0.00..41.00 rows=461 width=4)"),
        ("c >= 'x19'::char(5)", "(cost=0.00..36.00 rows=982 width=4)"),
        ("c >= 'x19  '::varchar", "(cost=0.00..36.00 rows=982 width=4)"),
    ],
)
def test_a_range_reads_its_constant_as_written(dsn: str, where: str, top: str) -> None:
    """However the bound is written, its trailing blanks (a cast's padding
    included) placed it in its histogram bin."""
    plan = _explain(dsn, {"a": _CHAR}, f"select b from {{a}} where {where}")
    assert plan[0] == f"Seq Scan on a  {top}"


@pytest.mark.backlog_fixed("RP-1313")
def test_a_bound_parameter_is_read_as_written(dsn: str) -> None:
    """So is one that is a Bind value."""
    t = f"bp_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        for stmt in (*_CHAR, "analyze {t}"):
            c.execute(stmt.format(t=t))
        try:
            tops = [
                c.execute(f"explain select b from {t} where c >= %s", (v,)).fetchall()[0][0]
                for v in ("x19  ", "x19")
            ]
        finally:
            c.execute(f"drop table {t}")
    assert [top.split("  ")[1] for top in tops] == [
        "(cost=0.00..36.00 rows=982 width=4)",
        "(cost=0.00..36.00 rows=981 width=4)",
    ]


@pytest.mark.backlog_fixed("RP-1586")
def test_a_text_constant_has_no_statistics(dsn: str) -> None:
    """Against `text` the column is cast, an expression with no statistics."""
    plan = _explain(dsn, {"a": _CHAR}, "select b from {a} where c >= 'x19  '::text")
    assert plan == [
        "Seq Scan on a  (cost=0.00..41.00 rows=667 width=4)",
        "  Filter: ((c)::text >= 'x19  '::text)",
    ]


@pytest.mark.backlog_fixed("RP-1586")
@pytest.mark.parametrize(
    ("where", "plan"),
    [
        (
            "c = 'x19'::text",
            ["(cost=0.00..41.00 rows=10 width=4)", "((c)::text = 'x19'::text)"],
        ),
        (
            "'x19'::text <= c",
            ["(cost=0.00..41.00 rows=667 width=4)", "('x19'::text <= (c)::text)"],
        ),
        (
            "c >= 'x19'::name",
            ["(cost=0.00..41.00 rows=667 width=4)", "((c)::text >= 'x19'::name)"],
        ),
        (
            "c >= 'x19  '::text and b < 1000",
            [
                "(cost=0.00..46.00 rows=333 width=4)",
                "((b < 1000) AND ((c)::text >= 'x19  '::text))",
            ],
        ),
        (
            "c between 'x15'::text and 'x19  '",
            [
                "(cost=0.00..46.00 rows=340 width=4)",
                "((c <= 'x19  '::bpchar) AND ((c)::text >= 'x15'::text))",
            ],
        ),
        (
            "c = any(array['x19'::text, 'x2'])",
            ["(cost=0.00..41.00 rows=20 width=4)", "((c)::text = ANY ('{x19,x2}'::text[]))"],
        ),
    ],
)
def test_a_char_column_met_with_text_is_an_expression(
    dsn: str, where: str, plan: list[str]
) -> None:
    """PostgreSQL 15.20 casts a `char(n)` operand meeting `text` or `name`
    to `text` (`rtrim1`): an expression of the column, with no statistics,
    its call charged, sorted after a cheaper qual, and a BETWEEN's other
    bound still the column's. Each was estimated from the column's
    statistics, or unpriced."""
    got = _explain(dsn, {"a": _CHAR}, f"select b from {{a}} where {where}")
    assert got == [f"Seq Scan on a  {plan[0]}", f"  Filter: {plan[1]}"]


@pytest.mark.backlog_fixed("RP-1586")
@pytest.mark.parametrize(
    ("where", "plan"),
    [
        (
            "lower(c) = any(array['x19', 'x2'])",
            ["(cost=0.00..46.00 rows=20 width=4)", "(lower((c)::text) = ANY ('{x19,x2}'::text[]))"],
        ),
        (
            "lower(c) <> all(array['x19', 'x2'])",
            [
                "(cost=0.00..46.00 rows=1980 width=4)",
                "(lower((c)::text) <> ALL ('{x19,x2}'::text[]))",
            ],
        ),
        (
            "c::text in ('x19', 'x2')",
            ["(cost=0.00..41.00 rows=20 width=4)", "((c)::text = ANY ('{x19,x2}'::text[]))"],
        ),
        (
            "b::text = any(array['5', '6']) and b < 1000",
            [
                "(cost=0.00..51.00 rows=10 width=4)",
                "((b < 1000) AND ((b)::text = ANY ('{5,6}'::text[])))",
            ],
        ),
    ],
)
def test_an_array_comparison_of_an_expression_is_priced(
    dsn: str, where: str, plan: list[str]
) -> None:
    """Found working RP-1586: `scalararraysel` over an expression with no
    statistics, each element its operator's default, and half an operator
    an element (`cost_qual_eval`); these were unpriced."""
    got = _explain(dsn, {"a": _CHAR}, f"select b from {{a}} where {where}")
    assert got == [f"Seq Scan on a  {plan[0]}", f"  Filter: {plan[1]}"]


@pytest.mark.backlog_fixed("RP-1586")
def test_a_columns_equality_under_two_collations_is_relabelled(dsn: str) -> None:
    """Found working RP-1586: one relation's equality of two columns is an
    equivalence class, and `canonicalize_ec_expression` relabels the member
    of the default collation to the class's (a `name` is `"C"`), as a
    join's already was (RP-1502). PostgreSQL 15.20."""
    table = [
        'create table {t} (t text, tc text collate "C", n name, b char(3), bc char(3) collate "C")'
    ]
    filters = [
        _explain(dsn, {"a": table}, f"select * from {{a}} where {w}")[1]
        for w in ("t = n", "n = t", "t = tc", "b = bc", "t = n and t = 'x'", "t < n")
    ]
    assert filters == [
        "  Filter: ((t)::text = n)",
        "  Filter: (n = (t)::text)",
        "  Filter: ((t)::text = tc)",
        "  Filter: ((b)::character(3) = bc)",
        "  Filter: (((t)::text = n) AND (t = 'x'::text))",
        "  Filter: (t < n)",
    ]


@pytest.mark.backlog_fixed("RP-1587")
def test_explain_folds_a_cast_constant(dsn: str) -> None:
    """A constant's length cast and relabel are folded into it."""
    plans = [
        _explain(dsn, {"a": _CHAR}, f"select b from {{a}} where c >= {k}")[1]
        for k in ("'x19'::char(5)", "'x19  '::varchar")
    ]
    assert plans == ["  Filter: (c >= 'x19  '::character(5))", "  Filter: (c >= 'x19  '::bpchar)"]


_CASTS = [
    "create table {t} (c char(5), v varchar(5), t text, n numeric(6,2), i int, b char(3))",
]


@pytest.mark.backlog_fixed("RP-1587")
@pytest.mark.parametrize(
    ("where", "folded"),
    [
        ("c >= 'x19'::varchar(2)", "(c >= 'x1'::bpchar)"),
        ("c >= 'x1234567'::char(5)", "(c >= 'x1234'::character(5))"),
        ("c >= 'x1'::char", "(c >= 'x'::character(1))"),
        ("c >= 'x19'::text::bpchar", "(c >= 'x19'::bpchar)"),
        ("c in ('x19'::varchar, 'x2'::varchar)", "(c = ANY ('{x19,x2}'::bpchar[]))"),
        ("c = any(array['x19'::varchar, 'x2'])", "(c = ANY ('{x19,x2}'::bpchar[]))"),
        ("c in ('a'::char(2), 'b'::varchar(3))", """(c = ANY ('{"a ",b}'::bpchar[]))"""),
        ("v >= 'abcdefg'::varchar(3)", "((v)::text >= 'abc'::text)"),
        ("v >= 'ab'::char(4)", "((v)::bpchar >= 'ab  '::character(4))"),
        ("t >= 'ab'::char(4)", "(t >= 'ab'::text)"),
        ("t >= 'ab'::varchar(1)", "(t >= 'a'::text)"),
        ("n >= 1.234::numeric(5,1)", "(n >= 1.2::numeric(5,1))"),
        ("n >= '1.234'::numeric(5,1)", "(n >= 1.2::numeric(5,1))"),
        ("i >= 1.6::numeric(3,0)", "((i)::numeric >= '2'::numeric(3,0))"),
        ("b = 'x'::char(5)", "(b = 'x    '::character(5))"),
        ("c >= 'ab'::char(2)::varchar", "(c >= 'ab'::bpchar)"),
        ("c >= ('ab'::varchar)::char(3)", "(c >= 'ab '::character(3))"),
    ],
)
def test_a_cast_constant_is_one_constant(dsn: str, where: str, folded: str) -> None:
    """Found working RP-1587: `eval_const_expressions` runs a chain of
    casts over a literal, the last cast's modifier applied (a `char(n)`
    truncated and padded, a `numeric(p,s)` rounded), and an operator's
    coercion of it, leaving one constant of the last type. PostgreSQL
    15.20."""
    got = _explain(dsn, {"a": _CASTS}, f"(costs off) select * from {{a}} where {where}")
    assert got == ["Seq Scan on a", f"  Filter: {folded}"]


@pytest.mark.backlog_fixed("RP-1587")
def test_a_view_prints_a_numeric_constant_bare_under_its_cast(dsn: str) -> None:
    """Found working RP-1587: `get_coercion_expr` prints a constant of the
    cast's own type unparenthesised, `1.234::numeric(5,1)`, and a view's
    definition is not folded. PostgreSQL 15.20."""
    name = f"v_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            c.execute(
                f"create view {name} as select 1 as a where 2 > 1.234::numeric(5,1)"
                " and 'x19'::char(5) > 'x'"
            )
            got = c.execute(f"select pg_get_viewdef('{name}')").fetchone()[0]
        finally:
            c.execute(f"drop view if exists {name}")
    assert got.splitlines()[-1] == (
        "  WHERE (((2)::numeric > 1.234::numeric(5,1)) AND ('x19'::character(5) > 'x'::bpchar));"
    )


@pytest.mark.backlog_fixed("RP-1588")
def test_a_range_on_an_unsized_bpchar_is_priced(dsn: str) -> None:
    plan = _explain(dsn, {"a": _UNSIZED}, "select b from {a} where d >= 'x19'")
    assert plan == [
        "Seq Scan on a  (cost=0.00..36.00 rows=981 width=4)",
        "  Filter: (d >= 'x19'::bpchar)",
    ]


_KEPT = [
    "create table {t} (d bpchar, b int, k bpchar primary key)",
    "insert into {t} select 'x'||i, i, 'k'||i from generate_series(1, 2000) i",
]
_KEPT_INDEXED = [*_KEPT, "create index on {t} (d)"]
_SIZED_KEY = [
    "create table {t} (k char(6) primary key, b int)",
    "insert into {t} select 'k'||i, i from generate_series(1, 2000) i",
]


@pytest.mark.backlog_fixed("RP-1588")
@pytest.mark.parametrize(
    ("table", "where", "plan"),
    [
        ("kept", "d = 'x19  '", ["Seq Scan on a  (cost=0.00..38.00 rows=1 width=4)"]),
        (
            "kept",
            "d < 'x5' and b < 1000",
            ["Seq Scan on a  (cost=0.00..43.00 rows=729 width=4)"],
        ),
        (
            "kept",
            "d in ('x19', 'x2')",
            [
                "Seq Scan on a  (cost=0.00..38.00 rows=2 width=4)",
                "  Filter: (d = ANY ('{x19,x2}'::bpchar[]))",
            ],
        ),
        (
            "kept",
            "d like 'x1%'",
            [
                "Seq Scan on a  (cost=0.00..38.00 rows=1111 width=4)",
                "  Filter: (d ~~ 'x1%'::text)",
            ],
        ),
        (
            "kept",
            "k >= 'k19'",
            [
                "Seq Scan on a  (cost=0.00..38.00 rows=981 width=4)",
                "  Filter: (k >= 'k19'::bpchar)",
            ],
        ),
        (
            "kept",
            "k = 'k5  '",
            [
                "Index Scan using a_pkey on a  (cost=0.28..8.29 rows=1 width=4)",
                "  Index Cond: (k = 'k5  '::bpchar)",
            ],
        ),
        (
            "indexed",
            "d >= 'x19'",
            [
                "Seq Scan on a  (cost=0.00..38.00 rows=981 width=4)",
                "  Filter: (d >= 'x19'::bpchar)",
            ],
        ),
        (
            "indexed",
            "d = 'x19'",
            [
                "Index Scan using a_d_idx on a  (cost=0.28..8.29 rows=1 width=4)",
                "  Index Cond: (d = 'x19'::bpchar)",
            ],
        ),
        (
            "indexed",
            "k >= 'k19' and b < 5",
            ["Seq Scan on a  (cost=0.00..43.00 rows=2 width=4)"],
        ),
        (
            "sized key",
            "k >= 'k19'",
            ["Seq Scan on a  (cost=0.00..36.00 rows=985 width=4)"],
        ),
        (
            "char",
            "c like 'x19'",
            [
                "Seq Scan on a  (cost=0.00..36.00 rows=1 width=4)",
                "  Filter: (c ~~ 'x19'::text)",
            ],
        ),
        (
            "char",
            "c not like 'x1%'",
            ["Seq Scan on a  (cost=0.00..36.00 rows=889 width=4)"],
        ),
        (
            "char",
            "c ~ '^x1'",
            ["Seq Scan on a  (cost=0.00..36.00 rows=1111 width=4)"],
        ),
    ],
)
def test_a_bpchar_clause_run_per_row_is_estimated_from_its_column(
    dsn: str, table: str, where: str, plan: list[str]
) -> None:
    """Found working RP-1588: a clause over a `bpchar` column runs per row
    here where its cells keep their blanks, or a pattern match must see a
    `char(n)` padded, or reads a key held trimmed in a field of its own;
    on PostgreSQL each is a column's clause, estimated from the column's
    statistics, an IN list costed by its elements and an index scan
    considered. Each was unpriced. A private PostgreSQL 15.20 cluster in
    C.UTF-8."""
    setup = {
        "kept": _KEPT,
        "indexed": _KEPT_INDEXED,
        "sized key": _SIZED_KEY,
        "char": _CHAR,
    }[table]
    got = _explain(dsn, {"a": setup}, f"select b from {{a}} where {where}")
    assert got[: len(plan)] == plan


@pytest.mark.backlog_fixed("RP-1589")
def test_two_bounds_alike_but_for_their_blanks(dsn: str) -> None:
    """Each is estimated as written, and they are not one clause that
    `process_duplicate_ors` could take out of the OR: each bound's datum as
    written rides beside its lowered comparison (RP-1589)."""
    plan = _explain(
        dsn,
        {"a": _CHAR},
        "select b from {a} where (c >= 'x19  ' and b < 1000) or (c >= 'x19' and b > 1500)",
    )
    assert plan[0] == "Seq Scan on a  (cost=0.00..51.00 rows=676 width=4)"


@pytest.mark.backlog_fixed("RP-1590")
def test_a_second_scan_of_a_table_is_numbered(dsn: str) -> None:
    """`select_rtable_names_for_explain` makes each scan's name unique; the
    second was named as the first (RP-1590, with RP-1749)."""
    plan = _explain(dsn, {"a": _CHAR}, "select b from {a} union all select b from {a}")
    assert [line.split("  (cost")[0] for line in plan[1:]] == [
        "  ->  Seq Scan on a",
        "  ->  Seq Scan on a a_1",
    ]


@pytest.mark.backlog_fixed("RP-1591")
@pytest.mark.parametrize(
    ("where", "top"),
    [
        ("b between symmetric 19 and 15", "(cost=0.00..51.00 rows=5 width=6)"),
        ("b >= any(array[1900])", "(cost=0.00..33.50 rows=101 width=6)"),
    ],
)
def test_a_symmetric_or_any_range_is_priced(dsn: str, where: str, top: str) -> None:
    plan = _explain(dsn, {"a": _CHAR}, f"select c from {{a}} where {where}")
    assert plan[0] == f"Seq Scan on a  {top}"


@pytest.mark.backlog_fixed("RP-1592")
def test_a_materialized_ctes_scan_prints_its_filter(dsn: str) -> None:
    plan = _explain(
        dsn,
        {"a": _CHAR},
        "with q as materialized (select b from {a} where b >= 1900) select * from q",
    )
    assert plan[3:] == ["          Filter: (b >= 1900)"]


def _explain_bound(dsn: str, setup: list[str], query: str, params: object) -> list[str]:
    """`query`'s EXPLAIN sent with `params` bound (psycopg's extended
    protocol), over a table `{t}` made by `setup` and analysed; the table
    is shown as `a`."""
    t = f"bp_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            for stmt in setup:
                c.execute(stmt.format(t=t))
            c.execute(f"analyze {t}")
            lines = [r[0] for r in c.execute(query.format(t=t), params).fetchall()]
        finally:
            c.execute(f"drop table if exists {t}")
    return [line.replace(t, "a") for line in lines]


_BOUND = [
    "create table {t} (c char(5), b int, t text, n numeric, d date)",
    "insert into {t} select 'x'||i, i, 't'||i, i, date '2020-01-01' + i"
    " from generate_series(1, 2000) i",
]


@pytest.mark.backlog_fixed("RP-1593")
@pytest.mark.parametrize(
    ("query", "params", "plan"),
    [
        (
            "(costs off) select b from {t} where c >= %s",
            ("x19  ",),
            ["Seq Scan on a", "  Filter: (c >= 'x19  '::bpchar)"],
        ),
        (
            "(costs off) select b from {t} where b = %s",
            (5,),
            ["Seq Scan on a", "  Filter: (b = '5'::smallint)"],
        ),
        (
            "(costs off) select b from {t} where t = %s and b > %s",
            ("t5", 3),
            ["Seq Scan on a", "  Filter: ((b > '3'::smallint) AND (t = 't5'::text))"],
        ),
        (
            "(costs off) select b from {t} where n < %s",
            (3,),
            ["Seq Scan on a", "  Filter: (n < '3'::numeric)"],
        ),
        (
            "(costs off) select b from {t} where b in (%s, %s)",
            (3, 4),
            ["Seq Scan on a", "  Filter: (b = ANY ('{3,4}'::integer[]))"],
        ),
        (
            "(costs off) select b from {t} where t like %s",
            ("t1%",),
            ["Seq Scan on a", "  Filter: (t ~~ 't1%'::text)"],
        ),
        (
            "(costs off) select b from {t} where d > %s",
            ("2020-03-01",),
            ["Seq Scan on a", "  Filter: (d > '2020-03-01'::date)"],
        ),
        (
            "select b from {t} where c >= %s",
            ("x19  ",),
            [
                "Seq Scan on a  (cost=0.00..40.00 rows=982 width=4)",
                "  Filter: (c >= 'x19  '::bpchar)",
            ],
        ),
        (
            "select b from {t} where b < %s",
            (30,),
            ["Seq Scan on a  (cost=0.00..40.00 rows=29 width=4)", "  Filter: (b < '30'::smallint)"],
        ),
        (
            "(costs off) select %s::int + b from {t} where b = 1",
            (7,),
            ["Seq Scan on a", "  Filter: (b = 1)"],
        ),
        (
            "(costs off) select b from {t} where t = %s",
            ("it's",),
            ["Seq Scan on a", "  Filter: (t = 'it''s'::text)"],
        ),
        (
            "(costs off) select b from {t} where t = %s or b is null",
            (None,),
            ["Seq Scan on a", "  Filter: (b IS NULL)"],
        ),
        (
            "(costs off, verbose) select b, %s::text from {t} where b = %s",
            ("q", 3),
            ["Seq Scan on public.a", "  Output: b, 'q'::text", "  Filter: (a.b = '3'::smallint)"],
        ),
        (
            "(analyze, costs off, timing off, summary off)"
            " select b from {t} where b < %s and t > %s",
            (50, "t3"),
            [
                "Seq Scan on a (actual rows=26 loops=1)",
                "  Filter: ((b < '50'::smallint) AND (t > 't3'::text))",
                "  Rows Removed by Filter: 1974",
            ],
        ),
    ],
)
def test_explain_prints_a_bound_parameters_filter(
    dsn: str, query: str, params: object, plan: list[str]
) -> None:
    """The unnamed statement's plan is a custom plan: each bound value is a
    Const in its Param's place (`eval_const_expressions` with
    `boundParams`), printed as a literal of its type, untyped where the
    client sent none. PostgreSQL 15.20, a private C.UTF-8 cluster."""
    assert _explain_bound(dsn, _BOUND, f"explain {query}", params) == plan


_BOUND_TYPES = [
    "create table {t} (b int, f float8, ok bool, ts timestamptz, by bytea, n numeric)",
    "insert into {t} select i, i/3.0, i%2=0,"
    " timestamptz '2020-01-01 00:00+00' + i * interval '1 hour',"
    " ('\\x0' || (i%10))::bytea, i from generate_series(1, 200) i",
]


@pytest.mark.backlog_fixed("RP-1593")
@pytest.mark.parametrize(
    ("where", "params", "filter_"),
    [
        ("ok = %s", (True,), "ok"),
        ("f > %s", (12.5,), "(f > '12.5'::double precision)"),
        ("n >= %s", (decimal.Decimal("10.50"),), "(n >= 10.50)"),
        (
            "ts < %s",
            (datetime.datetime(2020, 1, 2, tzinfo=datetime.timezone.utc),),
            "(ts < '2020-01-02 00:00:00+00'::timestamp with time zone)",
        ),
        ("by = %s", (b"\x05",), "(by = '\\x05'::bytea)"),
        ("b = any(%s)", ([3, 4],), "(b = ANY ('{3,4}'::smallint[]))"),
    ],
)
def test_a_bound_value_of_each_type_prints_as_its_constant(
    dsn: str, where: str, params: object, filter_: str
) -> None:
    """Found working RP-1593: each type's value prints through its output
    function, under its own type's label. PostgreSQL 15.20, with the
    session's TimeZone UTC."""
    plan = _explain_bound(
        dsn,
        ["set timezone = 'UTC'", *_BOUND_TYPES],
        f"explain (costs off) select b from {{t}} where {where}",
        params,
    )
    assert plan == ["Seq Scan on a", f"  Filter: {filter_}"]


_INTS = ["create table {t} (b int, s int2)"]


@pytest.mark.backlog_fixed("RP-1593")
@pytest.mark.parametrize(
    ("where", "folded"),
    [
        ("b in ('3'::smallint, '4'::smallint)", "(b = ANY ('{3,4}'::integer[]))"),
        ("b in (3::smallint, 4::smallint)", "(b = ANY ('{3,4}'::integer[]))"),
        ("b in (('3'::int2), ('4'::int2))", "(b = ANY ('{3,4}'::integer[]))"),
        ("s in (3, 4)", "(s = ANY ('{3,4}'::integer[]))"),
        ("b in ('3'::int8, 4)", "(b = ANY ('{3,4}'::bigint[]))"),
        ("b in (3, '4'::smallint, 5)", "(b = ANY ('{3,4,5}'::integer[]))"),
        ("b = any(array['3'::smallint, '4'::smallint])", "(b = ANY ('{3,4}'::smallint[]))"),
    ],
)
def test_an_in_list_of_cast_integers_is_one_array(dsn: str, where: str, folded: str) -> None:
    """Found working RP-1593: an IN list's member cast to another integer
    type is folded to its constant and coerced to the list's type, as
    `eval_const_expressions` folds the ArrayExpr. PostgreSQL 15.20."""
    got = _explain(dsn, {"a": _INTS}, f"(costs off) select b from {{a}} where {where}")
    assert got == ["Seq Scan on a", f"  Filter: {folded}"]


@pytest.mark.backlog_fixed("RP-1594")
def test_explain_execute_prints_the_prepared_plan(dsn: str) -> None:
    t = f"ex_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (a int, b int)")
        try:
            c.execute(f"prepare {t}_p(int) as select b from {t} where a = $1")
            plan = pg_answer(c, f"explain (costs off) execute {t}_p(5)")
        finally:
            c.execute(f"drop table {t}")
    assert plan == ("ok", [(f"Seq Scan on {t}",), ("  Filter: (a = 5)",)])
