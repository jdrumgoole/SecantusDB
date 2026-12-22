"""RP-1353's mixed arrays, and the tests of the divergences found while
working it (a view column over an array of a domain had no `pg_attribute`
row). Fixed with it: RP-1620, RP-1621 and RP-1622, then RP-1623 to
RP-1627; open: RP-1628.

The expected answers were measured on 2026-12-01 on a private, freshly
initdb'd PostgreSQL 15.20 cluster, over `_SETUP`.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_DROP = [
    "drop table if exists u1353 cascade",
    "drop domain if exists dint1353",
    "drop domain if exists dpos1353",
    "drop type if exists mood1353",
    "drop type if exists comp1353",
    "drop type if exists rng1353",
]

_SETUP = [
    "create domain dint1353 as int",
    "create domain dpos1353 as int check (value > 0)",
    "create type mood1353 as enum ('a')",
    "create type comp1353 as (i int)",
    "create type rng1353 as range (subtype = int4)",
    "create table u1353 (k int, dd dint1353, ad dint1353[], a int[],"
    " am mood1353[], ac comp1353[], ar rng1353[])",
]


@pytest.fixture
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for q in _DROP + _SETUP:
            c.execute(q)
        yield c
        for q in _DROP:
            c.execute(q)


def _view(c: psycopg.Connection, query: str) -> object:
    """The type of the view's column `x` in `pg_attribute`, and the view's
    text on one line; or the error."""
    try:
        c.execute(f"create view v1353 as {query}")
        types = c.execute(
            "select format_type(atttypid, atttypmod) from pg_attribute"
            " where attrelid = 'v1353'::regclass and attnum > 0"
        ).fetchall()
        text = c.execute("select pg_get_viewdef('v1353'::regclass)").fetchone()
        c.execute("drop view v1353")
    except psycopg.Error as e:
        return (e.sqlstate, str(e).splitlines()[0])
    assert text is not None
    return ([t for (t,) in types], " ".join(text[0].split()))


def _answer(c: psycopg.Connection, expr: str) -> object:
    """The value of `expr` as text and its type, or the error."""
    try:
        return c.execute(
            f"select x::text, pg_typeof(x)::text from (select {expr} as x) s"
        ).fetchone()
    except psycopg.Error as e:
        return (e.sqlstate, str(e).splitlines()[0])


# `select_common_type` reduces a domain to its base but not an array of
# one, and keeps the first of two types that coerce each way. The column
# was `text` and the printer resolved the mix to the base.
@pytest.mark.backlog_fixed("RP-1353")
def test_view_over_an_array_of_a_domain_mixed_with_its_base(conn: psycopg.Connection) -> None:
    queries = {
        "array[array[dd], array[k]]": (
            ["dint1353[]"],
            "SELECT ARRAY[ARRAY[u1353.dd], (ARRAY[u1353.k])::dint1353[]] AS x FROM u1353;",
        ),
        "array[array[k], array[dd]]": (
            ["integer[]"],
            "SELECT ARRAY[ARRAY[u1353.k], (ARRAY[u1353.dd])::integer[]] AS x FROM u1353;",
        ),
        "array[array[k], array[1.5]]": (
            ["numeric[]"],
            "SELECT ARRAY[(ARRAY[u1353.k])::numeric[], ARRAY[1.5]] AS x FROM u1353;",
        ),
        "coalesce(ad, a)": (
            ["dint1353[]"],
            "SELECT COALESCE(u1353.ad, (u1353.a)::dint1353[]) AS x FROM u1353;",
        ),
        "coalesce(array[dd], array[dd])": (
            ["dint1353[]"],
            "SELECT COALESCE(ARRAY[u1353.dd], ARRAY[u1353.dd]) AS x FROM u1353;",
        ),
        "array[dd] || array[dd]": (
            ["dint1353[]"],
            "SELECT (ARRAY[u1353.dd] || ARRAY[u1353.dd]) AS x FROM u1353;",
        ),
    }
    got = {q: _view(conn, f"select {q} as x from u1353") for q in queries}
    assert got == queries


# The attribute rows were looked up by the array type's `typname`
# (`_mood1353`), which names no type here, so each was left out.
@pytest.mark.backlog_fixed("RP-1620")
def test_view_column_of_a_user_types_array(conn: psycopg.Connection) -> None:
    conn.execute("create view w1353 as select am, k, ac, ar from u1353")
    got = conn.execute(
        "select attname, format_type(atttypid, atttypmod), attnum from pg_attribute"
        " where attrelid = 'w1353'::regclass and attnum > 0 order by attnum"
    ).fetchall()
    assert got == [
        ("am", "mood1353[]", 1),
        ("k", "integer", 2),
        ("ac", "comp1353[]", 3),
        ("ar", "rng1353[]", 4),
    ]


# An array of another type is coerced to the common type, a domain's CHECK
# included. It was not: COALESCE gave `{-1}` as a `dpos1353[]`, an untyped
# literal came back as `{"{-1}"}`, and sub-arrays of two types were 42846.
@pytest.mark.backlog_fixed("RP-1621")
def test_an_array_is_coerced_to_the_common_array_type(conn: psycopg.Connection) -> None:
    refused = (
        "23514",
        'value for domain dpos1353 violates check constraint "dpos1353_check"',
    )
    answers = {
        "coalesce(null::dpos1353[], array[-1])": refused,
        "coalesce(null::dpos1353[], '{-1}')": refused,
        "greatest(array[1]::dpos1353[], array[-1])": refused,
        "case when true then array[-1] else array[1]::dpos1353[] end": refused,
        "array[array[1::dpos1353], array[-1]]": refused,
        "(select count(y) from (values (array[1]::dpos1353[]), (array[-1])) v(y))": refused,
        "array[array[1::dpos1353], array[2]]": ("{{1},{2}}", "dpos1353[]"),
        "array[array[-1], array[1::dpos1353]]": ("{{-1},{1}}", "integer[]"),
        "coalesce(null::dpos1353[], '{3}')": ("{3}", "dpos1353[]"),
        "array[array[1], array[1.5]]": ("{{1},{1.5}}", "numeric[]"),
        "array[array[1], array['a']]": (
            "42846",
            "ARRAY could not convert type text[] to integer[]",
        ),
    }
    got = {e: _answer(conn, e) for e in answers}
    assert got == answers


# `transformCaseExpr` puts the ELSE first among the types it resolves; it
# came last here.
@pytest.mark.backlog_fixed("RP-1622")
def test_a_cases_else_is_the_first_of_its_types(conn: psycopg.Connection) -> None:
    answers = {
        "case when true then 'a'::varchar else 'b'::text end": ("a", "text"),
        "case when true then 'a'::text else 'b'::varchar end": ("a", "character varying"),
        "case when true then 'a'::name else 'b'::varchar end": ("a", "name"),
        "case when true then 1::oid else 2 end": ("1", "oid"),
        "case when true then array[1]::dint1353[] else array[2] end": ("{1}", "integer[]"),
        "case when true then array[1] else array[2]::dint1353[] end": ("{1}", "dint1353[]"),
        "octet_length(case when true then 'a'::char(3) else 'b'::text end)": ("1", "integer"),
    }
    got = {e: _answer(conn, e) for e in answers}
    assert got == answers


# `pg_attribute` has the domain; it had its base type.
@pytest.mark.backlog_fixed("RP-1623")
def test_view_column_of_a_scalar_domain(conn: psycopg.Connection) -> None:
    assert _view(conn, "select dd as x from u1353") == (
        ["dint1353"],
        "SELECT u1353.dd AS x FROM u1353;",
    )


@pytest.mark.backlog_fixed("RP-1623")
def test_view_columns_of_domain_elements_and_inner_views(conn: psycopg.Connection) -> None:
    """A subscripted array of a domain is the domain, a slice its array, and
    a view over a view keeps the inner view's domain columns (PostgreSQL
    15.20); the element shapes were the base type, and a view column of a
    domain array named its row type by oid."""
    conn.execute("create view w1353 as select ad as y, dd from u1353")
    got = [
        _view(conn, q)[0]
        for q in (
            "select ad[1] as x from u1353",
            "select (array[dd, dd])[1] as x from u1353",
            "select ad[1:1] as x from u1353",
            "select y[1] as x from w1353",
            "select dd as x from w1353",
            "select s.x from (select ad[1] as x from u1353) s",
            "select dd + 1 as x from u1353",
        )
    ]
    conn.execute("drop view w1353")
    assert got == [
        ["dint1353"],
        ["dint1353"],
        ["dint1353[]"],
        ["dint1353"],
        ["dint1353"],
        ["dint1353"],
        ["integer"],
    ]


# PostgreSQL keeps the first side's type; here both were 42804.
@pytest.mark.backlog_fixed("RP-1624")
def test_union_of_a_domain_array_and_its_base_array(conn: psycopg.Connection) -> None:
    got = [
        _view(conn, "select ad as x from u1353 union all select a from u1353"),
        _view(conn, "select a as x from u1353 union all select ad from u1353"),
    ]
    assert got == [
        (
            ["dint1353[]"],
            "SELECT u1353.ad AS x FROM u1353 UNION ALL SELECT u1353.a AS x FROM u1353;",
        ),
        (
            ["integer[]"],
            "SELECT u1353.a AS x FROM u1353 UNION ALL SELECT u1353.ad AS x FROM u1353;",
        ),
    ]


# A side converted to an array of a domain has each element checked
# against the domain's CHECK (PostgreSQL 15.20: 23514), and the first
# side's type stands, so `int[] UNION dpos[]` returns the rows unchecked.
@pytest.mark.backlog_fixed("RP-1624")
def test_union_into_a_domain_array_checks_its_elements(conn: psycopg.Connection) -> None:
    conn.execute("create table w1624 (ap dpos1353[], a int[])")
    try:
        conn.execute("insert into w1624 values (array[1]::dpos1353[], array[2, -1])")
        got = conn.execute(
            "select x::text from (select a x from w1624 union all select ap from w1624) s"
        ).fetchall()
        assert got == [("{2,-1}",), ("{1}",)]
        with pytest.raises(psycopg.errors.CheckViolation, match="dpos1353_check"):
            conn.execute(
                "select x::text from (select ap x from w1624 union all select a from w1624) s"
            ).fetchall()
    finally:
        conn.execute("drop table w1624")


# `anycompatiblearray` reduced the domain to its base; it was `dint1353[]`.
@pytest.mark.backlog_fixed("RP-1625")
def test_domain_array_concatenated_with_its_base_array(conn: psycopg.Connection) -> None:
    conn.execute("insert into u1353 (k, dd) values (5, 1)")
    got = conn.execute(
        "select x::text, pg_typeof(x)::text from (select array[dd] || array[k] as x from u1353) s"
    ).fetchall()
    assert got == [("{1,5}", "integer[]")]


# The element printed bare on PostgreSQL, and here as `(u1353.dd)::integer`.
@pytest.mark.backlog_fixed("RP-1626")
def test_viewdef_of_a_domain_element_appended(conn: psycopg.Connection) -> None:
    got = [
        _view(conn, "select array_append(ad, dd) as x from u1353"),
        _view(conn, "select ad || dd as x from u1353"),
    ]
    assert got == [
        (["dint1353[]"], "SELECT array_append(u1353.ad, u1353.dd) AS x FROM u1353;"),
        (["dint1353[]"], "SELECT (u1353.ad || u1353.dd) AS x FROM u1353;"),
    ]


# The mirror: with the base's element among them, the common type is the
# base, and the array of the domain is relabelled to the base's array.
@pytest.mark.backlog_fixed("RP-1626")
def test_viewdef_of_a_base_element_appended_to_a_domain_array(
    conn: psycopg.Connection,
) -> None:
    got = [
        _view(conn, f"select {e} as x from u1353")[1]
        for e in ("array_append(ad, k)", "ad || k", "k || ad", "ad || ad")
    ]
    assert got == [
        "SELECT array_append((u1353.ad)::integer[], u1353.k) AS x FROM u1353;",
        "SELECT ((u1353.ad)::integer[] || u1353.k) AS x FROM u1353;",
        "SELECT (u1353.k || (u1353.ad)::integer[]) AS x FROM u1353;",
        "SELECT (u1353.ad || u1353.ad) AS x FROM u1353;",
    ]


# 42804 on PostgreSQL; the interval was answered before RP-1627.
@pytest.mark.backlog_fixed("RP-1627")
def test_coalesce_of_an_interval_and_a_time(conn: psycopg.Connection) -> None:
    assert _answer(conn, "coalesce('1 day'::interval, '10:00'::time)") == (
        "42804",
        "COALESCE types interval and time without time zone cannot be matched",
    )


# A Values Scan evaluates a row as it is fetched; every row was evaluated
# first, so the second row's CHECK was 23514.
@pytest.mark.backlog_fixed("RP-1628")
def test_values_rows_past_a_limit_are_not_evaluated(conn: psycopg.Connection) -> None:
    got = _answer(conn, "(select y from (values (1::dpos1353), ((-1)::dpos1353)) v(y) limit 1)")
    assert got == ("1", "dpos1353")


# The rows the LIMIT fetches still fail, as does a row no LIMIT cuts, and
# a constant PostgreSQL folds at planning (`1/0`) fails wherever its row
# is (PostgreSQL 15.20).
@pytest.mark.backlog_fixed("RP-1628")
def test_values_rows_a_limit_fetches_are_evaluated(conn: psycopg.Connection) -> None:
    rows = "(values (1::dpos1353), ((-1)::dpos1353))"
    cases: list[tuple[str, object]] = [
        (f"select y from {rows} v(y) limit 1", [(1,)]),
        (f"select y from {rows} v(y) limit 2", "23514"),
        (f"select y from {rows} v(y)", "23514"),
        ("select y from (values (1::dpos1353), ((-1)::dpos1353), (1/0)) v(y) limit 1", "22012"),
    ]
    for q, want in cases:
        try:
            got: object = conn.execute(q).fetchall()
        except psycopg.Error as e:
            got = e.sqlstate
        assert got == want, q
