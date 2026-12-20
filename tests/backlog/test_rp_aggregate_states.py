"""Regression tests of what an aggregate's transition state answers: a
DISTINCT aggregate reads its values sorted (RP-1507), the variance of a
numeric NaN or infinity is NaN (RP-1508), and a float variance or regression
that overflows is an error (RP-1509). Those three, and the order of a
streamed join over a searched one (RP-1510), interval arithmetic past its
range (RP-1511), a timestamp `array_agg` collects (RP-1512) and a qualified
state function (RP-1513) were found working RP-1227; a user aggregate
with no schema of its own (RP-2002, the part still open: an
aggregate dropped with its state function's schema) was found working RP-1513. Every answer is
PostgreSQL 15.20's, measured on a private cluster."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import pg_answer

_INTS = "(values (3), (1), (2), (3), (null)) v(x)"
_JSONB = "(values ('2'::jsonb), ('10'), ('[1]'), ('1.0'), ('1')) v(x)"
_TEXT = "(values ('b'), ('a '), ('a'), ('B')) v(x)"
_FLOATS = "(values (1e16::float8), (-1e16), (1)) v(x)"
_PAIRS = "(values (3::float8, 1::float8), (1, 2), (3, 1), (2, 5)) v(y, x)"


@pytest.mark.backlog_fixed("RP-1507")
@pytest.mark.parametrize(
    ("sql", "row"),
    [
        (f"select json_agg(distinct x)::text from {_INTS}", "[1, 2, 3, null]"),
        (f"select jsonb_agg(distinct x)::text from {_INTS}", "[1, 2, 3, null]"),
        (f"select json_agg(distinct x)::text from {_JSONB}", "[1.0, 2, 10, [1]]"),
        (f"select array_agg(distinct x)::text from {_JSONB}", "{1.0,2,10,[1]}"),
        (f"select json_agg(distinct x)::text from {_TEXT}", '["B", "a", "a ", "b"]'),
        (
            "select json_object_agg(distinct k, v)::text"
            " from (values ('b', 1), ('a', 2), ('b', 1)) t(k, v)",
            '{ "a" : 2, "b" : 1 }',
        ),
        (f"select sum(distinct x)::text from {_FLOATS}", "0"),
        (f"select avg(distinct x)::text from {_FLOATS}", "0"),
    ],
)
def test_a_distinct_aggregate_reads_its_values_sorted(pg: Any, sql: str, row: str) -> None:
    """PostgreSQL sorts a DISTINCT aggregate's input and advances the state
    over the first of each run of equals. Only `array_agg` and `string_agg`
    sorted here (and jsonb as its text): every other aggregate read the
    values in the order they first arrived, so `json_agg(distinct x)` came
    out `[3, 1, 2, null]` and a float sum rounded another way."""
    assert pg_answer(pg, sql) == ("ok", [(row,)])


@pytest.mark.backlog_fixed("RP-1507")
def test_a_distinct_regression_reads_its_pairs_sorted(pg: Any) -> None:
    """The same over two arguments. The last digit depends on the order the
    pairs are added in and on how the build rounds a multiply-add, so the
    pairs already in order are the reference, on any platform."""
    ordered = "(values (1::float8, 2::float8), (2, 5), (3, 1)) v(y, x)"
    for func in ("corr", "regr_sxy", "regr_slope"):
        want = pg_answer(pg, f"select {func}(y, x)::text from {ordered}")
        assert want[0] == "ok"
        assert pg_answer(pg, f"select {func}(distinct y, x)::text from {_PAIRS}") == want


@pytest.mark.backlog_fixed("RP-1508")
@pytest.mark.parametrize("func", ["variance", "var_pop", "stddev", "stddev_pop"])
def test_the_variance_of_a_numeric_nan_or_infinity_is_nan(pg: Any, func: str) -> None:
    """`numeric_stddev_internal`: a NaN or an infinity counts as a value and
    makes the answer NaN. Both were skipped: `variance` of NaN and 1 was
    NULL and `var_pop` 0."""
    for special in ("NaN", "Infinity", "-Infinity"):
        sql = f"select {func}(x)::text from (values ('{special}'::numeric), (1)) v(x)"
        assert pg_answer(pg, sql) == ("ok", [("NaN",)])
    # One value: undefined for a sample, and NaN for a population.
    want = "NaN" if func.endswith("_pop") else None
    sql = f"select {func}(x)::text from (values ('Infinity'::numeric)) v(x)"
    assert pg_answer(pg, sql) == ("ok", [(want,)])


_OVERFLOW = ("err", "22003", "value out of range: overflow")


@pytest.mark.backlog_fixed("RP-1509")
@pytest.mark.parametrize("func", ["variance", "var_pop", "stddev", "stddev_pop"])
def test_a_float_variance_that_overflows_is_an_error(pg: Any, func: str) -> None:
    """`float8_accum` raises 22003 where finite values make an infinite
    sum; the variance was Infinity. One over an infinity is NaN."""
    sql = f"select {func}(x)::text from (values (1e308::float8), (-1e308)) v(x)"
    assert pg_answer(pg, sql) == _OVERFLOW
    sql = f"select {func}(x)::text from (values ('Infinity'::float8), (1)) v(x)"
    assert pg_answer(pg, sql) == ("ok", [("NaN",)])


@pytest.mark.backlog_fixed("RP-1509")
@pytest.mark.parametrize(
    "func",
    ["corr", "covar_pop", "regr_sxx", "regr_syy", "regr_sxy", "regr_slope", "regr_avgx"],
)
def test_a_regression_that_overflows_is_an_error(pg: Any, func: str) -> None:
    """`float8_regr_accum` raises it for the whole state, so even `regr_avgx`
    (1.5 here), which does not read the overflowed sum, fails."""
    sql = f"select {func}(y, x)::text from (values (1e200::float8, 1::float8), (-1e200, 2)) v(y, x)"
    assert pg_answer(pg, sql) == _OVERFLOW


@pytest.mark.backlog_fixed("RP-1509")
def test_regr_count_does_not_overflow(pg: Any) -> None:
    """`regr_count` only counts its pairs (`int8inc_float8_float8`)."""
    sql = "select regr_count(y, x) from (values (1e200::float8, 1::float8), (-1e200, 2)) v(y, x)"
    assert pg_answer(pg, sql) == ("ok", [(2,)])


@pytest.mark.backlog_fixed("RP-1510")
@pytest.mark.parametrize("aggregated", [False, True])
def test_a_streamed_join_runs_the_joins_below_it_by_their_plans(pg: Any, aggregated: bool) -> None:
    """PostgreSQL runs `jl JOIN jr JOIN jm` by its search (`jm` and `jr`
    hashed, merged with `jl`) under the nested loop over `jk`. A streamed
    join looked for a plan of its own at its top only, so a select's rows
    came out as written (1:1:1 first); an aggregate read them built whole,
    in the plan's order."""
    sizes = {"jl": ("b", 7), "jr": ("c", 5), "jm": ("d", 3), "jk": ("e", 4)}
    for name, (col, mod) in sizes.items():
        key = " primary key" if name in ("jl", "jr") else ""
        pg.execute(f"drop table if exists rp1510_{name}")
        pg.execute(f"create table rp1510_{name} (a int{key}, {col} int)")
        pg.execute(f"insert into rp1510_{name} select i, i % {mod} from generate_series(1, 60) i")
    joined = (
        "rp1510_jl jl join rp1510_jr jr on jl.b = jr.c join rp1510_jm jm on jr.a = jm.a"
        " join rp1510_jk jk on true"
    )
    row = "jl.a || ':' || jr.a || ':' || jk.a"
    try:
        if aggregated:
            got = pg_answer(pg, f"select string_agg({row}, ' ') from {joined}")
            assert got[0] == "ok"
            rows = got[1][0][0].split(" ")
        else:
            got = pg_answer(pg, f"select {row} from {joined}")
            assert got[0] == "ok"
            rows = [r[0] for r in got[1]]
    finally:
        for name in sizes:
            pg.execute(f"drop table rp1510_{name}")
    assert len(rows) == 31680
    assert rows[:3] == ["42:25:1", "42:25:2", "42:25:3"]
    assert rows[60:63] == ["14:25:1", "14:25:2", "14:25:3"]


_INTERVAL_RANGE = ("err", "22008", "interval out of range")


@pytest.mark.backlog_fixed("RP-1511")
@pytest.mark.parametrize(
    "expr",
    [
        "interval '178000000 years' + interval '178000000 years'",
        "interval '-178000000 years' - interval '178000000 years'",
        "interval '2147483647 days' + interval '1 day'",
        "interval '-2147483648 days' - interval '1 day'",
        "interval '2562047788:00:00' + interval '2562047788:00:00'",
        "- interval '-2147483648 days'",
    ],
)
def test_interval_arithmetic_past_its_range_is_an_error(pg: Any, expr: str) -> None:
    """`interval_pl`, `interval_mi` and `interval_um` check every field.
    None was checked: a debug server panicked and closed the connection,
    and a release one is built to wrap round to another interval."""
    assert pg_answer(pg, f"select ({expr})::text") == _INTERVAL_RANGE


@pytest.mark.backlog_fixed("RP-1511")
@pytest.mark.parametrize("call", ["sum(x)", "avg(x)", "sum(x) over ()", "avg(x) over ()"])
def test_an_interval_aggregate_past_its_range_is_an_error(pg: Any, call: str) -> None:
    """The aggregates add with `interval_pl`. They dropped an error of its,
    so it would have been NULL; the windowed ones still did."""
    values = "(values ('2147483647 days'::interval), ('1 day')) v(x)"
    assert pg_answer(pg, f"select ({call})::text from {values}") == _INTERVAL_RANGE


@pytest.mark.backlog_fixed("RP-1512")
def test_array_agg_of_a_stored_timestamp_keeps_its_microseconds(pg: Any) -> None:
    """A stored timestamp's sub-millisecond part is kept beside it, and
    `array_agg` collected the column without it: every element was
    `2020-01-01 00:00:00`."""
    pg.execute("drop table if exists rp1512_t")
    pg.execute("create table rp1512_t (i int, ts timestamp)")
    pg.execute(
        "insert into rp1512_t select i, timestamp '2020-01-01' + i * interval '1 microsecond'"
        " from generate_series(1, 3) i"
    )
    stamps = [f'"2020-01-01 00:00:00.00000{i}"' for i in (1, 2, 3)]
    up = "{" + ",".join(stamps) + "}"
    down = "{" + ",".join(reversed(stamps)) + "}"
    try:
        for call, want in (
            ("array_agg(ts order by i)", up),
            ("array_agg(distinct ts)", up),
            ("array_agg(ts order by ts desc)", down),
        ):
            assert pg_answer(pg, f"select {call}::text from rp1512_t") == ("ok", [(want,)])
    finally:
        pg.execute("drop table rp1512_t")


@pytest.mark.backlog_fixed("RP-1513")
def test_create_aggregate_takes_a_qualified_state_function(pg: Any) -> None:
    """PostgreSQL 15.20 creates the aggregate and answers 14; `rp1.addsq`
    was 42883 here, as only the bare name was looked for."""
    pg.execute("drop schema if exists rp1513 cascade")
    pg.execute("create schema rp1513")
    try:
        pg.execute(
            "create function rp1513.addsq(int, int) returns int language sql"
            " as 'select $1 + $2 * $2'"
        )
        made = pg_answer(
            pg,
            "create aggregate rp1513.sumsq(int)"
            " (sfunc = rp1513.addsq, stype = int, initcond = '0')",
        )
        assert made == ("ok", "CREATE AGGREGATE")
        got = pg_answer(pg, "select rp1513.sumsq(x) from (values (1), (2), (3)) v(x)")
        assert got == ("ok", [(14,)])
    finally:
        pg.execute("drop schema rp1513 cascade")


@pytest.mark.backlog_fixed("RP-1513")
def test_a_qualified_state_or_final_function_is_a_dependency(pg: Any) -> None:
    """With `sfunc = s.f` and `finalfunc = s.g`, PostgreSQL 15.20 answers
    `fin 14`, names both in `pg_aggregate`, and refuses to drop either
    function (2BP01) while the aggregate stands."""
    pg.execute("drop schema if exists rp1513b cascade")
    pg.execute("create schema rp1513b")
    try:
        pg.execute(
            "create function rp1513b.addsq(int, int) returns int language sql"
            " as 'select $1 + $2 * $2'"
        )
        pg.execute(
            "create function rp1513b.fin(int) returns text language sql as 'select ''fin '' || $1'"
        )
        made = pg_answer(
            pg,
            "create aggregate rp1513b.sumdep(int) (sfunc = rp1513b.addsq,"
            " stype = int, initcond = '0', finalfunc = rp1513b.fin)",
        )
        assert made == ("ok", "CREATE AGGREGATE")
        got = pg_answer(pg, "select rp1513b.sumdep(x) from (values (1), (2), (3)) v(x)")
        assert got == ("ok", [("fin 14",)])
        named = pg_answer(
            pg,
            "select aggtransfn::text, aggfinalfn::text from pg_aggregate"
            " where aggtransfn::text = 'rp1513b.addsq'",
        )
        assert named == ("ok", [("rp1513b.addsq", "rp1513b.fin")])
        for fn in ("rp1513b.addsq(int, int)", "rp1513b.fin(int)"):
            dropped = pg_answer(pg, f"drop function {fn}")
            assert dropped[:2] == ("err", "2BP01"), (fn, dropped)
    finally:
        pg.execute("drop schema rp1513b cascade")


@pytest.mark.backlog_fixed("RP-2002")
def test_a_user_aggregate_lives_in_its_schema(pg: Any) -> None:
    """PostgreSQL 15.20 finds `rp1513c.agg` by `regproc`, and `DROP SCHEMA
    ... CASCADE` drops the aggregate with its schema, so it can be made
    again. An aggregate had no schema: the cast was 42883, and the
    aggregate outlived its schema, so making it again was 42723."""
    pg.execute("drop schema if exists rp1513c cascade")
    make = "create aggregate rp1513c.agg(int) (sfunc = int4pl, stype = int, initcond = '0')"
    for _ in range(2):
        pg.execute("create schema rp1513c")
        try:
            assert pg_answer(pg, make) == ("ok", "CREATE AGGREGATE")
            got = pg_answer(pg, "select 'rp1513c.agg'::regproc::text")
            assert got == ("ok", [("rp1513c.agg",)])
        finally:
            pg.execute("drop schema rp1513c cascade")


@pytest.mark.backlog("RP-2002")
def test_an_aggregate_goes_with_its_state_functions_schema(pg: Any) -> None:
    """An aggregate depends on its state function (`pg_depend`, normal), so
    PostgreSQL 15.20's `DROP SCHEMA q CASCADE` of the function's schema
    drops the aggregate too, and it can be made again. Here the aggregate
    stays behind, naming a function that is gone."""
    pg.execute("drop schema if exists rp2002q cascade")
    pg.execute("drop aggregate if exists rp2002_agg(int)")
    pg.execute("create schema rp2002q")
    pg.execute(
        "create function rp2002q.addsq(int, int) returns int"
        " language sql immutable as 'select $1 + $2 * $2'"
    )
    try:
        pg.execute(
            "create aggregate rp2002_agg(int) (sfunc = rp2002q.addsq, stype = int, initcond = '0')"
        )
        pg.execute("drop schema rp2002q cascade")
        left = pg_answer(
            pg,
            "select count(*)::int from pg_aggregate where aggfnoid::text = 'rp2002_agg'",
        )
        assert left == ("ok", [(0,)])
    finally:
        pg.execute("drop schema if exists rp2002q cascade")
        pg.execute("drop aggregate if exists rp2002_agg(int)")
