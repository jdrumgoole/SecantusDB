"""Which WHERE conjuncts make an outer join an inner one
(`find_nonnullable_rels`; RP-1243, RP-1414, RP-1433), and the gaps found
while porting it (RP-1428..RP-1431, and RP-1427 and RP-1434, fixed here;
RP-1429, RP-1430, RP-1970 and RP-1973 fixed later; RP-1970..RP-1972 found with
RP-1429, RP-1974 and RP-1975 with RP-1430; RP-1431, the sublinks
`pull_up_sublinks` makes semijoins of, fixed later still, and
RP-1976..RP-1980 found with it).

Every join kind, count and error was measured on a private, freshly
initdb'd PostgreSQL 15.20 cluster with `_SETUP`'s objects. A conjunct wrongly
taken to prove the nullable side non-NULL would lose the NULL-extended
rows, so each case compares the row count beside the join kind.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1243_nonnullable"

_SETUP = [
    "create table e (a int, b text, ar text[])",
    "insert into e select g, 'v' || (g % 10),"
    " case when g % 2 = 0 then '{}'::text[] else array['v1'] end"
    " from generate_series(1, 1000) g",
    "create table s (a int, b text, f bool, ar text[], j jsonb)",
    "insert into s select g * 2,"
    " case when g % 5 = 0 then null else 'v' || (g % 7) end,"
    " case when g % 3 = 0 then null else g % 2 = 0 end,"
    " case when g % 4 = 0 then null else array['x' || g] end,"
    ' case when g % 6 = 0 then null else \'{"k": "z"}\'::jsonb end'
    " from generate_series(1, 300) g",
    "create domain posnn as int not null",
    "create domain pos as int check (value > 0)",
    "create type box2 as (w int)",
    "create function tobox(text) returns box2 language plpgsql immutable as"
    " $$ begin return row(1)::box2; end $$",
    "create cast (text as box2) with function tobox(text)",
    "create function ustrict(text) returns int language plpgsql immutable strict as"
    " $$ begin return coalesce(length($1), 99); end $$",
    "create function uloose(text) returns int language plpgsql immutable as"
    " $$ begin return coalesce(length($1), 99); end $$",
    "create function uvar(variadic text[]) returns int language plpgsql immutable strict as"
    " $$ begin return cardinality($1); end $$",
    "create function uvar2(int, variadic text[]) returns int language plpgsql immutable"
    " strict as $$ begin return cardinality($2); end $$",
    "create function usql(int) returns int language sql immutable as 'select $1 * 2'",
    "create function ubool(int) returns bool language sql as 'select $1 > 5'",
    "create function ucoal(int) returns int language sql as 'select coalesce($1, 0)'",
    "create function uvolbody(int) returns int language sql immutable as"
    " 'select $1 + (random() * 0)::int'",
    "create function unamed(x int) returns int language sql as 'select x * 2'",
    "create function undef(a int, b int default 10, c int default 100) returns int"
    " language sql as 'select a + b * 2 + c * 3'",
    "create function utwice(int) returns int language sql as 'select $1 + $1'",
    "create function udef(int, int default 3) returns int language sql as 'select $1 + $2'",
    "create function uouter(int) returns int language sql as 'select usql($1) + 1'",
    "create function uvsql(variadic int[]) returns int language sql as 'select $1[1]'",
    "create function uisnn(int) returns bool language sql as 'select $1 is not null'",
    "create function usecdef(int) returns int language sql security definer as 'select $1 * 2'",
    "create function utwo(int, int) returns int language sql as 'select $2 * 2'",
    "create function urec(int) returns int language sql as"
    " 'select case when $1 > 0 then urec($1 - 1) else 0 end'",
    "create function length(int) returns int language plpgsql immutable as"
    " $$ begin return 7; end $$",
    "analyze e",
    "analyze s",
]


@pytest.fixture(scope="module")
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    dsn = _dsn(rust_pg)
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")
        admin.execute(f"create database {_DB}")
    with psycopg.connect(f"{dsn} dbname={_DB}", autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
        yield c
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")


def _join_and_count(conn: psycopg.Connection, cond: str) -> tuple:
    """Whether `e left join s` is still a LEFT join, and the rows it gives."""
    query = f"select e.a, s.a from e left join s on e.a = s.a where {cond}"
    plan = pg_answer(conn, f"explain (costs off) {query}")
    if plan[0] != "ok":
        return plan
    kind = "left" if any("Left Join" in r[0] for r in plan[1]) else "inner"
    count = pg_answer(conn, f"select count(*) from ({query}) q")
    return (kind, count[1][0][0]) if count[0] == "ok" else count


# The conjunct, the join it leaves and the rows it gives on PostgreSQL 15.20.
CASES = {
    "length(s.b) > 1": ("inner", 240),
    "length(s.b) > coalesce(e.a, 1)": ("inner", 0),
    "substring(s.b from 1 for 1) = 'v'": ("inner", 240),
    "array_to_string(s.ar, ',') = 'x1'": ("inner", 1),
    "s.b || 'x' = 'v1x'": ("inner", 34),
    "-abs(s.a) < -4": ("inner", 298),
    "s.a not between 3 and 590": ("inner", 6),
    "s.b not like 'v1%'": ("inner", 206),
    "s.b !~ '^v1'": ("inner", 206),
    "s.b in ('v1', 'v2')": ("inner", 69),
    "s.b not in ('v1', 'v2')": ("inner", 171),
    "e.b in (s.b, s.b)": ("inner", 26),
    "e.b not in (s.b, 'v1')": ("inner", 214),
    "s.b = any('{}'::text[])": ("inner", 0),
    "s.b <> all(array['v1'])": ("inner", 206),
    "s.b <> all(array[e.b])": ("inner", 214),
    "(s.b = 'v1' or s.a = 4)": ("inner", 35),
    "(s.b = 'v1' and e.a > 3) or s.a = 4": ("inner", 34),
    "s.b is not null or s.a = 4": ("inner", 240),
    "(s.b = 'v1' or false)": ("inner", 34),
    "not (s.b = 'v1' and s.a = 4)": ("inner", 300),
    "not (s.b = 'v1' or e.a = 4)": ("inner", 205),
    "not (s.b = any(array['x']))": ("inner", 240),
    "s.f": ("inner", 100),
    "not s.f": ("inner", 100),
    "s.f is not unknown": ("inner", 200),
    "(s.a > 4) is true": ("inner", 298),
    "(s.a is null) = false": ("inner", 300),
    "s.b is distinct from null": ("inner", 240),
    "not (row(s.a, s.b) is null)": ("inner", 300),
    "(s.a, s.b) <> (2, 'v1')": ("inner", 299),
    "(s.a, s.b) not in ((2, 'v1'), (3, 'v2'))": ("inner", 299),
    "s.j ->> 'k' = 'z'": ("inner", 250),
    "jsonb_extract_path_text(s.j, 'k') = 'z'": ("inner", 250),
    "make_interval(days => s.a) > '1 day'": ("inner", 300),
    "s.b collate \"C\" < 'v2'": ("inner", 68),
    "(s.a::text)::int > 5": ("inner", 298),
    "ustrict(s.b) > 1": ("inner", 240),
    "uloose(s.b) > s.a": ("inner", 9),
    "uvar(variadic s.ar) = 1": ("inner", 225),
    "coalesce(s.b, 'zz') = 'zz'": ("left", 760),
    "concat(s.b, 'x') = 'x'": ("left", 760),
    "quote_nullable(s.b) = 'NULL'": ("left", 760),
    "array_to_string(s.ar, ',', '*') = 'x1'": ("left", 1),
    "array_append(s.ar, 'q') = array['q']": ("left", 775),
    "s.ar || array['x'] = array['x']": ("left", 775),
    "nullif(s.b, 'v1') = 'v2'": ("left", 35),
    "greatest(s.a, 3) = 3": ("left", 701),
    "case when s.b is null then 1 else 2 end = 1": ("left", 760),
    "int4range(s.a, null) @> 5": ("left", 702),
    "(s.b = 'v1' or e.b = 'v2')": ("left", 125),
    "(s.b = 'v1' or s.b is null)": ("left", 794),
    "not (s.b = 'v1' and e.a = 4)": ("left", 1000),
    "not (s.b is not null)": ("left", 760),
    "s.f is not true": ("left", 900),
    "s.f is unknown": ("left", 800),
    "s.b is distinct from 'v1'": ("left", 966),
    "s.b <> all('{}'::text[])": ("left", 1000),
    "s.b <> all(e.ar)": ("left", 500),
    "not (s.b = any(e.ar))": ("left", 500),
    "(s.b = any(e.ar)) = (e.a < 0)": ("left", 500),
    "e.b in (s.b, 'v1')": ("left", 126),
    "(s.a, s.b) < (2, 'v1')": ("left", 0),
    "(s.a is not null)::int::bool": ("left", 300),
    "jsonb_extract_path_text('{\"v1\": \"z\"}'::jsonb, s.b) = 'z'": ("left", 34),
    "s.a::pos > 1": ("left", 300),
    "(s.b::box2) = row(1)::box2": ("left", 1000),
    "uloose(s.b) > 1": ("left", 1000),
    "length(s.a) = 7": ("left", 1000),
    "(s.b in (select b from e e9)) or s.a = 1": ("left", 240),
    "not (s.b in (select b from e e9 where e9.a < 3))": ("left", 171),
}

# The items these conjuncts were found under, where not RP-1243.
_OR = {"(s.b = 'v1' or s.a = 4)", "(s.b = 'v1' and e.a > 3) or s.a = 4"}
_DOMAIN = {"s.a::pos > 1"}


def _case(cond: str) -> object:
    item = "RP-1414" if cond in _OR else "RP-1433" if cond in _DOMAIN else "RP-1243"
    return pytest.param(cond, marks=pytest.mark.backlog_fixed(item), id=cond)


@pytest.mark.parametrize("cond", [_case(c) for c in CASES])
def test_a_conjunct_reduces_the_join_only_where_it_is_strict(
    cond: str, conn: psycopg.Connection
) -> None:
    """The WHERE reduced a LEFT join only for a comparison of columns,
    casts and arithmetic, or an `IS NOT NULL`."""
    assert _join_and_count(conn, cond) == CASES[cond]


@pytest.mark.backlog_fixed("RP-1433")
def test_a_domain_cast_of_the_nullable_side_sees_its_null_rows(
    conn: psycopg.Connection,
) -> None:
    """A cast to a domain was taken as strict, so the LEFT join was made
    inner, the NULL-extended rows never reached the domain's NOT NULL and
    the query answered 300. `CoerceToDomain` proves nothing on PostgreSQL
    15.20, which raises."""
    assert pg_answer(
        conn, "select count(*) from e left join s on e.a = s.a where s.a::posnn > 1"
    ) == ("err", "23502", "domain posnn does not allow null values")


@pytest.mark.backlog_fixed("RP-1243")
def test_concatenation_is_typed_by_the_cte_and_not_the_table_it_hides(
    conn: psycopg.Connection,
) -> None:
    """`||` is strict over text, not over arrays. A CTE that hides a table
    of the same name types its columns: read as the table's text, the
    conjunct would lose the 997 NULL-extended rows (PostgreSQL 15.20)."""
    assert pg_answer(
        conn,
        "with s as (select a, array['q'] as b from e where a < 4)"
        " select count(*) from e left join s on e.a = s.a"
        " where s.b || array['z'] = array['z']",
    ) == ("ok", [(997,)])


# The FROM and WHERE of a join of two columns, and its rows on PostgreSQL 15.20.
NAMED_LIKE_EQUALS = {
    "e join s on e.a is distinct from s.a where e.a < 4": 899,
    "e join s on s.b = any(e.ar)": 17000,
    "e join s on e.a = s.a where s.b = any('{v1,v2}')": 69,
    "e join s on e.a = s.a where s.b = all('{v1}')": 34,
    "e join s on e.a = s.a where s.a > any('{100,200}')": 250,
    "e join s on e.a = s.a where s.b is distinct from 'v1'": 266,
    "e join s on e.a = s.a where 'v1' is distinct from s.b": 266,
    "e left join s on e.a = s.a where s.b is distinct from 'v1'": 966,
    "e join s on e.a = s.a where s.b is not distinct from null": 60,
    "e left join s on e.a = s.a where s.b is not distinct from null": 760,
    "e join s on e.a = s.a where s.f is distinct from true": 200,
    "e join s on e.a = s.a where nullif(s.f, true)": 0,
}


@pytest.mark.backlog_fixed("RP-1434")
@pytest.mark.parametrize("join", list(NAMED_LIKE_EQUALS))
def test_only_an_operator_is_read_as_one_in_a_two_table_join(
    join: str, conn: psycopg.Connection
) -> None:
    """The two-table join path, taken when the select list names columns,
    read a conjunct by its operator's name alone. The parser names `IS
    DISTINCT FROM`, NULLIF and `= ANY (...)` `=` too, so each was run as
    an equality: `s.b is distinct from 'v1'` answered the rows where `s.b`
    is 'v1'."""
    answer = pg_answer(conn, f"select e.a, s.a from {join}")
    assert answer[0] == "ok", answer
    assert len(answer[1]) == NAMED_LIKE_EQUALS[join]


@pytest.mark.backlog_fixed("RP-1427")
def test_strict_variadic_packs_before_the_null_test(conn: psycopg.Connection) -> None:
    """A STRICT VARIADIC function tested its arguments for NULL before it
    packed them, so all three were NULL. PostgreSQL 15.20: packed arguments
    are an array, not NULL."""
    assert pg_answer(
        conn,
        "select uvar(null, 'x'), uvar(null::text), uvar(variadic null::text[])",
    ) == ("ok", [(2, 1, None)])


@pytest.mark.backlog_fixed("RP-1427")
def test_strict_variadic_with_fixed_arguments_and_explicit_arrays(
    conn: psycopg.Connection,
) -> None:
    """Only a NULL fixed argument, or a NULL array passed with VARIADIC,
    skips the call; an explicit array with a NULL element is an array
    (PostgreSQL 15.20)."""
    assert pg_answer(
        conn,
        "select uvar(variadic array['a', null]), uvar(variadic array[]::text[]),"
        " uvar2(1, null), uvar2(null, 'x'), uvar2(1, variadic array[null]::text[]),"
        " uvar2(1, variadic null::text[])",
    ) == ("ok", [(2, 0, 1, None, 1, None)])
    assert pg_answer(conn, "select * from uvar(null, 'x')") == ("ok", [(2,)])


@pytest.mark.backlog_fixed("RP-1427")
def test_a_strict_variadic_where_keeps_the_null_extended_rows(
    conn: psycopg.Connection,
) -> None:
    """The NULL-extended rows' `uvar(s.b, 'x')` is 2, so the LEFT join keeps
    all of them (PostgreSQL 15.20: a Hash Left Join, 1000 rows)."""
    assert _join_and_count(conn, "uvar(s.b, 'x') = 2") == ("left", 1000)


@pytest.mark.backlog_fixed("RP-1428")
def test_malformed_array_literal_detail(conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20's DETAIL beside the 22P02, which `secantusd-pg`
    left out until 2026-12-03."""
    answer: tuple = ()
    try:
        conn.execute("select 'x'::text::int[]")
    except psycopg.Error as e:
        answer = (e.sqlstate, e.diag.message_primary, e.diag.message_detail)
    assert answer == (
        "22P02",
        'malformed array literal: "x"',
        'Array value must start with "{" or dimension information.',
    )


@pytest.mark.backlog_fixed("RP-1429")
def test_explain_of_a_user_casts_field(conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 plans it, the test the join's Filter. Here it was
    42P01: join removal's reader walked no field selection, took `s` for a
    relation nothing read, and planned the WHERE without it."""
    answer = pg_answer(
        conn,
        "explain (costs off) select count(*) from e left join s on e.a = s.a"
        " where (s.b::box2).w > 0",
    )
    assert answer[0] == "ok", answer
    assert "Filter: (((s.b)::box2).w > 0)" in [r[0].strip() for r in answer[1]]


# A `LANGUAGE sql` function's call in the WHERE, the join it leaves and the
# rows it gives on PostgreSQL 15.20: `inline_function` makes a call its body
# before `reduce_outer_joins` runs, and one it does not inline is judged by
# its strictness.
INLINED = {
    "usql(s.a) > 5": ("inner", 299),
    # A boolean body stands where the call does: at the top level, or NOT'd.
    "ubool(s.a)": ("inner", 298),
    "not ubool(s.a)": ("inner", 2),
    "ubool(s.a) is not true": ("left", 702),
    "uisnn(s.a)": ("inner", 300),
    "usql(s.a) is null": ("left", 700),
    # A body that is not strict proves nothing.
    "ucoal(s.a) > 5": ("left", 298),
    # A parameter named in the body, a DEFAULT, and a body calling another.
    "unamed(s.a) > 5": ("inner", 299),
    "udef(s.a) > 5": ("inner", 299),
    "uouter(s.a) > 5": ("inner", 299),
    # Only the parameter the body reads is proven.
    "utwo(e.a, s.a) > 5": ("inner", 299),
    "utwo(s.a, e.a) > 5": ("left", 998),
    # A parameter used twice is inlined over a cheap argument only: a
    # plpgsql function's COST of 100 is too dear.
    "utwice(s.a) > 5": ("inner", 299),
    "utwice(length(s.b)) > 1": ("inner", 240),
    "utwice(ustrict(s.b)) > 5": ("left", 0),
    # Not inlined: an IMMUTABLE function with a VOLATILE body, SECURITY
    # DEFINER, and a VARIADIC one whose array subscript proves nothing.
    "uvolbody(s.a) > 5": ("left", 298),
    "usecdef(s.a) > 5": ("left", 299),
    "uvsql(s.a) > 5": ("left", 298),
}


@pytest.mark.backlog_fixed("RP-1430")
@pytest.mark.parametrize("cond", list(INLINED))
def test_an_inlined_function_reduces_the_join(cond: str, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 inlined the SQL function first; the walk once read
    only the call, and a SQL function is not STRICT by default."""
    assert _join_and_count(conn, cond) == INLINED[cond]


@pytest.mark.backlog_fixed("RP-1974")
def test_a_user_function_called_with_named_arguments(conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 binds `x => s.a` to the parameter named `x`; here
    it was 0A000 `NamedArgExpr is not supported yet`."""
    assert _join_and_count(conn, "unamed(x => s.a) > 5") == ("inner", 299)
    assert pg_answer(conn, "select unamed(x => 3)") == ("ok", [(6,)])


@pytest.mark.backlog_fixed("RP-1974")
@pytest.mark.parametrize(
    ("call", "answer"),
    [
        ("undef(1, c => 5)", ("ok", [(36,)])),
        ("undef(c => 5, a => 1)", ("ok", [(36,)])),
        ("undef(a => 1, b => 2, c => 3)", ("ok", [(14,)])),
        (
            "undef(1, a => 2)",
            ("err", "42883", "function undef(integer, a => integer) does not exist"),
        ),
        ("undef(z => 1)", ("err", "42883", "function undef(z => integer) does not exist")),
        ("undef(b => 1)", ("err", "42883", "function undef(b => integer) does not exist")),
    ],
)
def test_named_arguments_to_a_user_function_with_defaults(
    call: str, answer: tuple, conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's answers: named arguments placed by name, the rest
    defaulted, and a call no parameter list takes by name is 42883."""
    assert pg_answer(conn, f"select {call}") == answer


@pytest.mark.backlog("RP-1975")
def test_a_sql_function_recursing_two_thousand_deep(conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20, at its default `max_stack_depth` of 2MB, runs it."""
    assert pg_answer(conn, "select urec(2000)") == ("ok", [(0,)])


@pytest.mark.backlog_fixed("RP-1431")
@pytest.mark.parametrize(
    "cond",
    [
        "s.b in (select b from e e9 where e9.a < 3)",
        "s.b < any (select b from e e9)",
        "exists (select 1 from e e9 where e9.a = s.a)",
    ],
)
def test_a_pulled_up_subquery_reduces_the_join(cond: str, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 makes a semijoin of the subquery, whose quals
    prove `s` non-NULL: no Left Join is left in the plan. Here the
    subquery proved nothing, and the join stayed a Hash Left Join."""
    assert _join_and_count(conn, cond)[0] == "inner"


def _kind_and_count(conn: psycopg.Connection, tail: str) -> tuple:
    """Whether `select 1 <tail>` keeps a LEFT join, and its rows: `tail`
    is a FROM clause, or a WHERE condition over `e left join s`."""
    if not tail.startswith("from "):
        tail = f"from e left join s on e.a = s.a where {tail}"
    query = f"select 1 {tail}"
    plan = pg_answer(conn, f"explain (costs off) {query}")
    if plan[0] != "ok":
        return plan
    kind = "left" if any("Left Join" in r[0] for r in plan[1]) else "inner"
    count = pg_answer(conn, f"select count(*) from ({query}) q")
    return (kind, count[1][0][0]) if count[0] == "ok" else count


# Which sublinks `pull_up_sublinks` makes a semijoin of, whose quals then
# reduce the join, with the join kind and rows of PostgreSQL 15.20.
PULLED_UP = {
    # EXISTS: its WHERE is the semijoin's quals.
    "exists (select 1 where s.a > 0)": ("inner", 300),
    "exists (select 1 from s s2 where s2.a = s.a)": ("inner", 300),
    "exists (select 1 from e e9 where a = s.a)": ("inner", 300),
    "exists (select 1 from e e9 where e9.a = s.a and e9.b = e.b)": ("inner", 300),
    "exists (select 1 from e e9 where e9.a = s.a group by e9.b)": ("inner", 300),
    "exists (select 1 from e e9 where e9.a = s.a limit 1)": ("inner", 300),
    "exists (select 1 from e e9 where e9.a = s.a limit null)": ("inner", 300),
    "exists (select 1 from e e9 where e9.a = s.a limit all)": ("inner", 300),
    # ... but not when the subquery's own `s` is the one read, its quals
    # are not strict, or `simplify_EXISTS_query` cannot drop its target
    # list (a LIMIT other than a positive constant, OFFSET, an aggregate,
    # HAVING, a window, a set-returning target, FOR UPDATE, a set
    # operation), nor with a WITH, a volatile qual, or an outer column
    # read outside its WHERE.
    "exists (select 1 from s where s.a = e.a)": ("left", 300),
    "exists (select 1 from e e9 where e9.a = coalesce(s.a, 1))": ("left", 1000),
    "exists (select 1 from e e9 where e9.a = s.a or e9.a = 1)": ("left", 1000),
    "exists (select 1 from e e9 where e9.a = s.a limit 0)": ("left", 0),
    "exists (select 1 from e e9 where e9.a = s.a offset 0)": ("left", 300),
    "exists (select count(*) from e e9 where e9.a = s.a)": ("left", 1000),
    "exists (select 1 from e e9 where e9.a = s.a having count(*) > 0)": ("left", 300),
    "exists (select row_number() over () from e e9 where e9.a = s.a)": ("left", 300),
    "exists (select generate_series(1, 2) from e e9 where e9.a = s.a)": ("left", 300),
    "exists (select 1 from e e9 where e9.a = s.a for update)": ("left", 300),
    "exists (select 1 from e e9 where e9.a = s.a union all select 1)": ("left", 1000),
    "exists (with q as (select a from e) select 1 from q where q.a = s.a)": ("left", 300),
    "exists (select 1 from e e9 where e9.a = s.a and random() > 2)": ("left", 0),
    "exists (select s.a from e e9 where e9.a = 1)": ("left", 1000),
    # The subquery's own relations: a derived table, a function, a join,
    # a system column, typed by the subquery's FROM.
    "exists (select 1 from (select a from e) q where q.a = s.a)": ("inner", 300),
    "exists (select 1 from (select a from e) q where a = s.a)": ("inner", 300),
    "exists (select 1 from generate_series(1, 600) g where g = s.a)": ("inner", 300),
    "exists (select 1 from e e9 left join e e8 on e8.a = e9.a where e8.a = s.a)": ("inner", 300),
    "exists (select 1 from e e9 where ctid = '(0,1)' and e9.a = s.a)": ("inner", 0),
    "exists (select 1 from e e9 where e9.b || s.b = 'v1v1')": ("inner", 34),
    "exists (select 1 from e e9 where (e9.a, e9.b) = (s.a, s.b))": ("inner", 26),
    "exists (select 1 from e e9 where e9.a is not distinct from s.a)": ("left", 300),
    "exists (select 1 from e e9 where e9.a = s.a)"
    " and exists (select 1 from e e8 where e8.b = s.b)": ("inner", 240),
    # A sublink in the semijoin's quals is pulled up in turn when it reads
    # one level only; one reading both is left a SubPlan.
    "exists (select 1 from e e9 where exists (select 1 from e e8 where e8.a = s.a))": (
        "inner",
        300,
    ),
    "exists (select 1 from e e9 where e9.a = e.a and s.b in (select b from e e8))": (
        "inner",
        240,
    ),
    "exists (select 1 from e e9 where e9.a = e.a and e9.b in (select s.b from e e8))": (
        "left",
        26,
    ),
    "exists (select 1 from e e9 where exists"
    " (select 1 from e e8 where e8.a = s.a and e8.a = e9.a))": ("left", 300),
    # Only a top-level conjunct is pulled up.
    "exists (select 1 from e e9 where e9.a = s.a) is true": ("left", 300),
    "not exists (select 1 from e e9 where e9.a = s.a)": ("left", 700),
    # IN / ANY: the test expression against the subquery's column.
    "(s.a, s.b) in (select a, b from s s2)": ("inner", 240),
    "s.a + 0 in (select a from e e9)": ("inner", 300),
    "s.a = any (select a from e e9)": ("inner", 300),
    "s.b in (select b from e e9) and e.a > 0": ("inner", 240),
    "s.b in (select b from e e9 union select 'x')": ("inner", 240),
    "s.b in (with q as (select b from e) select b from q)": ("inner", 240),
    "s.b in (select b from e e9 where random() > 2)": ("inner", 0),
    "s.b in (select x from (select b as x from e) q)": ("inner", 240),
    "s.b in (select g::text from generate_series(1, 3) g)": ("inner", 0),
    "s.f in (select true)": ("inner", 100),
    "row(s.a, s.b) in (select a, b from s s2)": ("inner", 240),
    # ... but not a correlated subquery, a test that is not strict or is
    # volatile, or an ALL.
    "s.b in (select b from e e9 where e9.a = e.a)": ("left", 26),
    "s.a in (select e9.a from e e9 where e9.a = s.a)": ("left", 300),
    "s.b in (select e9.b from e e9 where exists (select 1 from e e8 where e8.a = s.a))": (
        "left",
        240,
    ),
    "coalesce(s.a, 0) in (select a from e e9)": ("left", 300),
    "s.a + random()::int in (select a from e e9)": ("left", 300),
    "s.a <> all (select a from e e9)": ("left", 0),
    # In an ON: an outer join's sublink is pulled up only over its
    # nullable side, an inner join's over either.
    "from e left join (s left join e e2 on s.a = e2.a) on e.a = s.a"
    " and exists (select 1 from e e9 where e9.a = e2.a)": ("left", 1000),
    "from e left join (s left join e e2 on s.a = e2.a) on e.a = s.a"
    " and e2.a in (select a from e e9)": ("left", 1000),
    "from e left join (s left join e e2 on s.a = e2.a) on e.a = s.a"
    " and exists (select 1 from e e9 where e9.a = e2.a and e9.b = e.b)": ("left", 1000),
    "from e join (s left join e e2 on s.a = e2.a) on e.a = s.a"
    " and exists (select 1 from e e9 where e9.a = e2.a and e9.b = e.b)": ("inner", 300),
    # Each outer join whose nullable side the semijoin's quals read.
    "from e right join s on e.a = s.a where exists (select 1 from e e9 where e9.b = e.b)": (
        "inner",
        300,
    ),
    "from s left join e on e.a = s.a left join e e2 on e2.a = e.a"
    " where exists (select 1 from e e9 where e9.a = e2.a)": ("inner", 300),
}

# The join below an ON's sublink: PostgreSQL 15.20's plan for each of the
# first two keeps the outer LEFT join and makes `s left join e2` a Hash
# Join; the third keeps both outer joins (the lower drawn as a Hash Right
# Join).
REDUCED_UNDER_ON = {
    "from e left join (s left join e e2 on s.a = e2.a) on e.a = s.a"
    " and exists (select 1 from e e9 where e9.a = e2.a)": 1,
    "from e left join (s left join e e2 on s.a = e2.a) on e.a = s.a"
    " and e2.a in (select a from e e9)": 1,
    "from e left join (s left join e e2 on s.a = e2.a) on e.a = s.a"
    " and exists (select 1 from e e9 where e9.a = e2.a and e9.b = e.b)": 2,
}


@pytest.mark.backlog_fixed("RP-1431")
@pytest.mark.parametrize("tail", list(PULLED_UP))
def test_a_sublink_reduces_the_join_as_pull_up_sublinks_does(
    tail: str, conn: psycopg.Connection
) -> None:
    """The join kind and rows PostgreSQL 15.20 gives: a sublink proves
    what the quals of the semijoin it is pulled up to do, and nothing when
    it is not pulled up."""
    assert _kind_and_count(conn, tail) == PULLED_UP[tail]


@pytest.mark.backlog_fixed("RP-1431")
@pytest.mark.parametrize("tail", list(REDUCED_UNDER_ON))
def test_an_on_sublink_reduces_the_join_below_it(tail: str, conn: psycopg.Connection) -> None:
    """How many outer joins PostgreSQL 15.20 leaves: a sublink over the
    nullable side alone reduces the join below it."""
    plan = _plan(conn, f"select 1 {tail}")
    assert isinstance(plan, list), plan
    outer = ("Left Join", "Right Join", "Full Join")
    assert sum(any(k in r for k in outer) for r in plan) == REDUCED_UNDER_ON[tail]


def _plan(conn: psycopg.Connection, query: str) -> object:
    answer = pg_answer(conn, f"explain (costs off) {query}")
    return [r[0] for r in answer[1]] if answer[0] == "ok" else answer


_LEFT_JOIN_LEAVES = [
    "Hash Left Join",
    "  Hash Cond: (e.a = s.a)",
    "  ->  Seq Scan on e",
    "  ->  Hash",
    "        ->  Seq Scan on s",
]


def _under(node: str, lines: list[str], filt: str | None = None) -> list[str]:
    """`lines` as the child of `node`, a Filter after its Hash Cond."""
    body = lines[:2] + ([f"  Filter: {filt}"] if filt else []) + lines[2:]
    return [node] + [f"  ->  {body[0]}"] + [f"      {x}" for x in body[1:]]


# A column of the nullable side read only inside a field selection, a
# subscript, an ARRAY[], an aggregate's FILTER or ORDER BY: the plan
# PostgreSQL 15.20 prints (`costs off`), each 42P01 here before RP-1429.
EXPRESSION_READS = {
    "select count(*) from e left join s on e.a = s.a where array[s.a] <> '{1}'": _under(
        "Aggregate", _LEFT_JOIN_LEAVES, "(ARRAY[s.a] <> '{1}'::integer[])"
    ),
    "select count(*) from e left join s on e.a = s.a where (array[s.a])[1] > 0": _under(
        "Aggregate", _LEFT_JOIN_LEAVES, "((ARRAY[s.a])[1] > 0)"
    ),
    "select count(*) from e left join s on e.a = s.a where s.ar[1] > 'x'": _under(
        "Aggregate", _LEFT_JOIN_LEAVES, "(s.ar[1] > 'x'::text)"
    ),
    "select count(*) filter (where s.a > 0) from e left join s on e.a = s.a": _under(
        "Aggregate", _LEFT_JOIN_LEAVES
    ),
    "select string_agg(e.b, ',' order by s.b) from e left join s on e.a = s.a": _under(
        "Aggregate", _LEFT_JOIN_LEAVES
    ),
    "select e.a from e left join s on e.a = s.a order by (s.b::box2).w": [
        "Sort",
        "  Sort Key: (((s.b)::box2).w)",
        "  ->  Hash Left Join",
        "        Hash Cond: (e.a = s.a)",
        "        ->  Seq Scan on e",
        "        ->  Hash",
        "              ->  Seq Scan on s",
    ],
    "select e.a, (s.b::box2).w from e left join s on e.a = s.a": _LEFT_JOIN_LEAVES,
    "select e.a, (s.b::box2).* from e left join s on e.a = s.a": _LEFT_JOIN_LEAVES,
    "select count(*) from e join s on e.a = s.a where (s.b::box2).w > 0": [
        "Aggregate",
        "  ->  Hash Join",
        "        Hash Cond: (e.a = s.a)",
        "        ->  Seq Scan on e",
        "        ->  Hash",
        "              ->  Seq Scan on s",
        "                    Filter: (((b)::box2).w > 0)",
    ],
}


@pytest.mark.backlog_fixed("RP-1429")
@pytest.mark.parametrize("query", list(EXPRESSION_READS))
def test_explain_reads_a_column_under_an_expression(query: str, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 keeps the join: `s` is read. The reader that
    judged it unread walked no field selection, subscript, ARRAY[] or
    aggregate FILTER / ORDER BY."""
    assert _plan(conn, query) == EXPRESSION_READS[query]


@pytest.mark.backlog_fixed("RP-1973")
@pytest.mark.parametrize(
    "query, key",
    [
        ("select sum(e.a) over (partition by s.b) from e join s on e.a = s.a", "s.b"),
        (
            "select sum(e.a) over (partition by s.b order by e.a desc)"
            " from e left join s on e.a = s.a",
            "s.b, e.a DESC",
        ),
    ],
)
def test_a_windows_sort_key_over_a_join(query: str, key: str, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 prefixes each key with its relation; here the
    relation alone was printed (`Sort Key: s`)."""
    plan = _plan(conn, query)
    assert isinstance(plan, list), plan
    assert f"Sort Key: {key}" in [r.strip() for r in plan]


@pytest.mark.backlog_fixed("RP-1970")
@pytest.mark.parametrize(
    "query, filt",
    [
        ("select count(*) from s where uloose(s.b) > 0", "(uloose(b) > 0)"),
        ("select count(*) from e join s on e.a = s.a where uloose(s.b) > 0", "(uloose(b) > 0)"),
        (
            "select count(*) from e left join s on e.a = s.a where uloose(s.b) > 0",
            "(uloose(s.b) > 0)",
        ),
        ("select count(*) from s where (tobox(s.b)).w > 0", "((tobox(b)).w > 0)"),
        (
            "select count(*) from e join s on e.a = s.a where (tobox(s.b)).w > 0",
            "((tobox(b)).w > 0)",
        ),
        (
            "select count(*) from e left join s on e.a = s.a where (tobox(s.b)).w > 0",
            "((tobox(s.b)).w > 0)",
        ),
    ],
)
def test_explain_prints_a_user_functions_call(
    query: str, filt: str, conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20 prints the call in the Filter."""
    plan = _plan(conn, query)
    assert isinstance(plan, list), plan
    assert f"Filter: {filt}" in [r.strip() for r in plan]


@pytest.mark.backlog_fixed("RP-1970")
@pytest.mark.parametrize(
    "query, expected",
    [
        (
            "select count(*) from s where uloose(s.b) > 0",
            [
                "Aggregate  (cost=82.00..82.01 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..81.75 rows=100 width=0)",
                "        Filter: (uloose(b) > 0)",
            ],
        ),
        (
            "select count(*) from e join s on e.a = s.a where uloose(s.b) > 0",
            [
                "Aggregate  (cost=106.00..106.01 rows=1 width=8)",
                "  ->  Hash Join  (cost=83.00..105.75 rows=100 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=81.75..81.75 rows=100 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..81.75 rows=100 width=4)",
                "                    Filter: (uloose(b) > 0)",
            ],
        ),
        (
            "select count(*) from e left join s on e.a = s.a where uloose(s.b) > 0",
            [
                "Aggregate  (cost=111.08..111.09 rows=1 width=8)",
                "  ->  Hash Left Join  (cost=9.75..110.25 rows=333 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        Filter: (uloose(s.b) > 0)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=6.00..6.00 rows=300 width=7)",
                "              ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=7)",
            ],
        ),
        (
            "select count(*) from s where (tobox(s.b)).w > 0",
            [
                "Aggregate  (cost=82.00..82.01 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..81.75 rows=100 width=0)",
                "        Filter: ((tobox(b)).w > 0)",
            ],
        ),
        (
            "select count(*) from e join s on e.a = s.a where (tobox(s.b)).w > 0",
            [
                "Aggregate  (cost=106.00..106.01 rows=1 width=8)",
                "  ->  Hash Join  (cost=83.00..105.75 rows=100 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=81.75..81.75 rows=100 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..81.75 rows=100 width=4)",
                "                    Filter: ((tobox(b)).w > 0)",
            ],
        ),
        (
            "select count(*) from e left join s on e.a = s.a where (tobox(s.b)).w > 0",
            [
                "Aggregate  (cost=111.08..111.09 rows=1 width=8)",
                "  ->  Hash Left Join  (cost=9.75..110.25 rows=333 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        Filter: ((tobox(s.b)).w > 0)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=6.00..6.00 rows=300 width=7)",
                "              ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=7)",
            ],
        ),
        (
            "select * from s where usql(a) > 10",
            [
                "Seq Scan on s  (cost=0.00..7.50 rows=100 width=52)",
                "  Filter: ((a * 2) > 10)",
            ],
        ),
        (
            "select * from s where ucoal(a) > 10",
            [
                "Seq Scan on s  (cost=0.00..6.75 rows=100 width=52)",
                "  Filter: (COALESCE(a, 0) > 10)",
            ],
        ),
        (
            "select * from s where utwice(uloose(b)) > 0",
            [
                "Seq Scan on s  (cost=0.00..156.75 rows=100 width=52)",
                "  Filter: (utwice(uloose(b)) > 0)",
            ],
        ),
        (
            "select count(*) from s where uloose(s.b) > 0 and s.a > 100",
            [
                "Aggregate  (cost=82.71..82.72 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..82.50 rows=83 width=0)",
                "        Filter: ((a > 100) AND (uloose(b) > 0))",
            ],
        ),
        (
            "select count(*) from e join s on e.a = s.a where uloose(s.b) > 0 and s.a > 100",
            [
                "Aggregate  (cost=106.32..106.33 rows=1 width=8)",
                "  ->  Hash Join  (cost=83.54..106.12 rows=83 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=82.50..82.50 rows=83 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..82.50 rows=83 width=4)",
                "                    Filter: ((a > 100) AND (uloose(b) > 0))",
            ],
        ),
        (
            "select count(*) from s where (tobox(s.b)).w > 0 and s.a > 100",
            [
                "Aggregate  (cost=82.71..82.72 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..82.50 rows=83 width=0)",
                "        Filter: ((a > 100) AND ((tobox(b)).w > 0))",
            ],
        ),
        (
            "select count(*) from e join s on e.a = s.a where (tobox(s.b)).w > 0 and s.a > 100",
            [
                "Aggregate  (cost=106.32..106.33 rows=1 width=8)",
                "  ->  Hash Join  (cost=83.54..106.12 rows=83 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=82.50..82.50 rows=83 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..82.50 rows=83 width=4)",
                "                    Filter: ((a > 100) AND ((tobox(b)).w > 0))",
            ],
        ),
        (
            "select count(*) from s where length(s.b) > 1 and s.a > 100",
            [
                "Aggregate  (cost=8.46..8.47 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..8.25 rows=83 width=0)",
                "        Filter: ((a > 100) AND (length(b) > 1))",
            ],
        ),
        (
            "select count(*) from s where s.a + 1 > 5 and s.a > 100",
            [
                "Aggregate  (cost=8.46..8.47 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..8.25 rows=83 width=0)",
                "        Filter: ((a > 100) AND ((a + 1) > 5))",
            ],
        ),
        (
            "select count(*) from s where s.ar = '{x3}' and s.a + 1 > 5",
            [
                "Aggregate  (cost=8.25..8.26 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..8.25 rows=1 width=0)",
                "        Filter: ((ar = '{x3}'::text[]) AND ((a + 1) > 5))",
            ],
        ),
        (
            "select count(*) from s where s.j ->> 'k' = 'z'",
            [
                "Aggregate  (cost=7.50..7.51 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..7.50 rows=2 width=0)",
                "        Filter: ((j ->> 'k'::text) = 'z'::text)",
            ],
        ),
        (
            "select count(*) from s where s.j @> '{\"k\": \"z\"}' or s.j ? 'q'",
            [
                "Aggregate  (cost=8.12..8.13 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..7.50 rows=250 width=0)",
                "        Filter: ((j @> '{\"k\": \"z\"}'::jsonb) OR (j ? 'q'::text))",
            ],
        ),
        (
            "select count(*) from e join s on e.a = s.a where s.j ->> 'k' = 'z' and s.a > 100",
            [
                "Aggregate  (cost=30.03..30.04 rows=1 width=8)",
                "  ->  Hash Join  (cost=8.26..30.02 rows=1 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=8.25..8.25 rows=1 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..8.25 rows=1 width=4)",
                "                    Filter: ((a > 100) AND ((j ->> 'k'::text) = 'z'::text))",
            ],
        ),
    ],
)
def test_explain_prices_a_user_functions_call(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """`cost_qual_eval` charges a user function's call its `procost`, a
    field of its composite result nothing more, and `order_qual_clauses`
    runs it after a cheaper qual; a `LANGUAGE sql` body `inline_function`
    can inline replaces the call first. A field selection's conjunct is
    pushed to its relation's scan; a `jsonb` field operator costs its
    function's; a mixed WHERE's expressions are priced beside its column
    comparisons and an array column's. Each plan is a private PostgreSQL
    15.20 cluster's (2026-12-24)."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1970")
@pytest.mark.parametrize(
    "query, count",
    [
        ("select count(*) from s where uloose(s.b) > 0", 300),
        ("select count(*) from e join s on e.a = s.a where uloose(s.b) > 0", 300),
        ("select count(*) from e left join s on e.a = s.a where uloose(s.b) > 0", 1000),
        ("select count(*) from s where (tobox(s.b)).w > 0", 300),
        ("select count(*) from e join s on e.a = s.a where (tobox(s.b)).w > 0", 300),
        ("select count(*) from e left join s on e.a = s.a where (tobox(s.b)).w > 0", 1000),
        ("select count(*) from s where uloose(s.b) > 0 and s.a > 100", 250),
        ("select count(*) from e join s on e.a = s.a where uloose(s.b) > 0 and s.a > 100", 250),
        ("select count(*) from s where (tobox(s.b)).w > 0 and s.a > 100", 250),
        ("select count(*) from e join s on e.a = s.a where (tobox(s.b)).w > 0 and s.a > 100", 250),
        ("select count(*) from s where length(s.b) > 1 and s.a > 100", 200),
        ("select count(*) from s where s.a + 1 > 5 and s.a > 100", 250),
        ("select count(*) from s where s.ar = '{x3}' and s.a + 1 > 5", 1),
        ("select count(*) from s where s.j ->> 'k' = 'z'", 250),
        ("select count(*) from s where s.j @> '{\"k\": \"z\"}' or s.j ? 'q'", 250),
        ("select count(*) from e join s on e.a = s.a where s.j ->> 'k' = 'z' and s.a > 100", 208),
    ],
)
def test_a_pushed_user_call_keeps_its_rows(
    query: str, count: int, conn: psycopg.Connection
) -> None:
    """The counts a private PostgreSQL 15.20 cluster gives: a field
    selection's conjunct now runs in its relation's scan."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert answer[1][0][0] == count


@pytest.mark.backlog_fixed("RP-1971")
@pytest.mark.parametrize(
    "query",
    [
        "select count(*) from s where s.b collate \"C\" > 'v3'",
        "select count(*) from e left join s on e.a = s.a where s.b collate \"C\" > 'v3'",
    ],
)
def test_explain_prints_a_collate(query: str, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 prints it as the scan's `Filter: ((b)::text >
    'v3'::text)`."""
    plan = _plan(conn, query)
    assert isinstance(plan, list), plan
    assert "Filter: ((b)::text > 'v3'::text)" in [r.strip() for r in plan]


@pytest.mark.backlog_fixed("RP-1972")
@pytest.mark.parametrize(
    "join",
    ["s", "e join s on e.a = s.a", "e left join s on e.a = s.a"],
)
def test_explain_refuses_a_row_cast_of_the_wrong_width(join: str, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20 refuses it in parse analysis, as the statement is;
    EXPLAIN printed a plan before the planner checked the ROW's width."""
    answer = pg_answer(
        conn,
        f"explain (costs off) select count(*) from {join} where (row(s.a, s.b)::box2).w > 0",
    )
    assert answer == ("err", "42846", "cannot cast type record to box2")


@pytest.mark.backlog("RP-1976")
def test_a_double_not_exists_is_not_pulled_up(conn: psycopg.Connection) -> None:
    """`pull_up_sublinks` looks through no NOT but a NOT EXISTS's, and the
    double NOT is folded only after it: PostgreSQL 15.20 keeps the LEFT
    join."""
    tail = "not not exists (select 1 from e e9 where e9.a = s.a)"
    assert _kind_and_count(conn, tail) == ("left", 300)


@pytest.mark.backlog_fixed("RP-1977")
def test_a_subquery_reads_the_outer_row_in_its_on_and_its_where(
    conn: psycopg.Connection,
) -> None:
    """PostgreSQL 15.20's answer; this raised 42P02 `there is no parameter $1`
    when the run-once rewrite missed the `$1` in the JOIN ON."""
    query = (
        "select count(*) from e where exists"
        " (select 1 from e e9 join e e8 on e8.a = e.a where e9.a = e.a)"
    )
    assert pg_answer(conn, query) == ("ok", [(1000,)])


@pytest.mark.backlog_fixed("RP-1978")
@pytest.mark.parametrize(
    "query, rows",
    [
        ("select array['v1'] || null::text", [(["v1", None],)]),
        (
            "select count(*) from e left join s on e.a = s.a"
            " where exists (select 1 from e e9 where e9.ar || s.b = array['v1'])",
            [(34,)],
        ),
    ],
)
def test_an_array_appends_a_null_element(query: str, rows: list, conn: psycopg.Connection) -> None:
    """`text[] || text` is `array_append`, which appends a NULL element
    (PostgreSQL 15.20); the array came back unchanged here before the fix."""
    assert pg_answer(conn, query) == ("ok", rows)


@pytest.mark.backlog_fixed("RP-1979")
@pytest.mark.parametrize(
    "query",
    ["select 'v1' like any (select b from e)", "select 'v1' like any (array['v1', 'x'])"],
)
def test_like_any(query: str, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20's answer; this raised 42883 `operator does not
    exist: text ~~ text`."""
    assert pg_answer(conn, query) == ("ok", [(True,)])


@pytest.mark.backlog_fixed("RP-1980")
def test_a_full_join_reduced_to_right_is_drawn_right(conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20's plan; here a Hash Left Join with the sides
    swapped."""
    assert _plan(conn, "select 1 from e full join s on e.a = s.a where s.a > 0") == [
        "Hash Right Join",
        "  Hash Cond: (e.a = s.a)",
        "  ->  Seq Scan on e",
        "  ->  Hash",
        "        ->  Seq Scan on s",
        "              Filter: (a > 0)",
    ]


@pytest.mark.backlog_fixed("RP-1980")
@pytest.mark.parametrize(
    "query, expected",
    [
        (
            "select 1 from e full join s on e.a = s.a where s.a > 0",
            [
                "Hash Right Join  (cost=10.50..35.25 rows=300 width=4)",
                "  Hash Cond: (e.a = s.a)",
                "  ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "  ->  Hash  (cost=6.75..6.75 rows=300 width=4)",
                "        ->  Seq Scan on s  (cost=0.00..6.75 rows=300 width=4)",
                "              Filter: (a > 0)",
            ],
        ),
        (
            "select count(*) from e full join s on e.a = s.a where s.a > 0",
            [
                "Aggregate  (cost=36.00..36.01 rows=1 width=8)",
                "  ->  Hash Right Join  (cost=10.50..35.25 rows=300 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=6.75..6.75 rows=300 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..6.75 rows=300 width=4)",
                "                    Filter: (a > 0)",
            ],
        ),
        (
            "select * from e full join s on e.a = s.a where s.a > 100",
            [
                "Hash Right Join  (cost=9.88..34.12 rows=250 width=80)",
                "  Hash Cond: (e.a = s.a)",
                "  ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
                "  ->  Hash  (cost=6.75..6.75 rows=250 width=52)",
                "        ->  Seq Scan on s  (cost=0.00..6.75 rows=250 width=52)",
                "              Filter: (a > 100)",
            ],
        ),
        (
            "select count(*) from e full join s on e.a = s.a where e.a > 0",
            [
                "Aggregate  (cost=39.50..39.51 rows=1 width=8)",
                "  ->  Hash Left Join  (cost=9.75..37.00 rows=1000 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..20.50 rows=1000 width=4)",
                "              Filter: (a > 0)",
                "        ->  Hash  (cost=6.00..6.00 rows=300 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=4)",
            ],
        ),
        (
            "select count(*) from s full join e on e.a = s.a where s.a > 0",
            [
                "Aggregate  (cost=36.00..36.01 rows=1 width=8)",
                "  ->  Hash Right Join  (cost=10.50..35.25 rows=300 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=6.75..6.75 rows=300 width=4)",
                "              ->  Seq Scan on s  (cost=0.00..6.75 rows=300 width=4)",
                "                    Filter: (a > 0)",
            ],
        ),
    ],
)
def test_a_full_join_a_where_reduces_is_priced(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """`reduce_outer_joins` makes the FULL join a RIGHT (or LEFT) one,
    drawn and priced as a private PostgreSQL 15.20 cluster draws it
    (2026-12-24)."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1611")
@pytest.mark.parametrize(
    "query, expected",
    [
        (
            "select * from s where ar[1] = 'x3' and b is null",
            [
                "Seq Scan on s  (cost=0.00..6.75 rows=1 width=52)",
                "  Filter: ((b IS NULL) AND (ar[1] = 'x3'::text))",
            ],
        ),
        (
            "select count(*) from s where (ar || b)[2] is null",
            [
                "Aggregate  (cost=6.75..6.76 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..6.75 rows=2 width=0)",
                "        Filter: (((ar || b))[2] IS NULL)",
            ],
        ),
        (
            "select count(*) from s where (b || ar)[1] = 'v1'",
            [
                "Aggregate  (cost=7.50..7.51 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..7.50 rows=2 width=0)",
                "        Filter: (((b || ar))[1] = 'v1'::text)",
            ],
        ),
        (
            "select * from s where ar = array['x3']",
            [
                "Seq Scan on s  (cost=0.00..6.75 rows=1 width=52)",
                "  Filter: (ar = '{x3}'::text[])",
            ],
        ),
        (
            "select * from s where (ar || 'q'::text)[2] = 'q'",
            [
                "Seq Scan on s  (cost=0.00..7.50 rows=2 width=52)",
                "  Filter: (((ar || 'q'::text))[2] = 'q'::text)",
            ],
        ),
        (
            "select * from s where ('p'::text || ar)[1] = 'p'",
            [
                "Seq Scan on s  (cost=0.00..7.50 rows=2 width=52)",
                "  Filter: ((('p'::text || ar))[1] = 'p'::text)",
            ],
        ),
        (
            "select * from s where ar = array['a b', 'c']",
            [
                "Seq Scan on s  (cost=0.00..6.75 rows=1 width=52)",
                "  Filter: (ar = '{\"a b\",c}'::text[])",
            ],
        ),
        (
            "select * from s where ar <> array['x3'] and a > 5",
            [
                "Seq Scan on s  (cost=0.00..7.50 rows=222 width=52)",
                "  Filter: ((ar <> '{x3}'::text[]) AND (a > 5))",
            ],
        ),
        (
            "select count(*) from s where (ar || array['q'])[2] = 'q' and a > 100",
            [
                "Aggregate  (cost=8.25..8.26 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..8.25 rows=1 width=0)",
                "        Filter: ((a > 100) AND (((ar || '{q}'::text[]))[2] = 'q'::text))",
            ],
        ),
        (
            "select count(*) from s where ar[1] like 'x1%'",
            [
                "Aggregate  (cost=6.75..6.76 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..6.75 rows=2 width=0)",
                "        Filter: (ar[1] ~~ 'x1%'::text)",
            ],
        ),
        (
            "select * from s where (ar)[1:1] = '{x3}'",
            [
                "Seq Scan on s  (cost=0.00..6.75 rows=2 width=52)",
                "  Filter: (ar[1:1] = '{x3}'::text[])",
            ],
        ),
        (
            "select * from s where ar[a] = 'x3'",
            [
                "Seq Scan on s  (cost=0.00..6.75 rows=2 width=52)",
                "  Filter: (ar[a] = 'x3'::text)",
            ],
        ),
        (
            "select * from e join s on e.a = s.a where s.ar[1] = 'x3'",
            [
                "Hash Join  (cost=6.78..28.55 rows=2 width=80)",
                "  Hash Cond: (e.a = s.a)",
                "  ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
                "  ->  Hash  (cost=6.75..6.75 rows=2 width=52)",
                "        ->  Seq Scan on s  (cost=0.00..6.75 rows=2 width=52)",
                "              Filter: (ar[1] = 'x3'::text)",
            ],
        ),
        (
            "select * from s where (ar || array['q'])[2] = 'q'",
            [
                "Seq Scan on s  (cost=0.00..7.50 rows=2 width=52)",
                "  Filter: (((ar || '{q}'::text[]))[2] = 'q'::text)",
            ],
        ),
        (
            "select count(*) from s where (s.ar)[1] = 'x3'",
            [
                "Aggregate  (cost=6.75..6.76 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..6.75 rows=2 width=0)",
                "        Filter: (ar[1] = 'x3'::text)",
            ],
        ),
        (
            "select * from s where (s.ar)[1] = 'x3' and s.a + 1 > 5",
            [
                "Seq Scan on s  (cost=0.00..8.25 rows=1 width=52)",
                "  Filter: ((ar[1] = 'x3'::text) AND ((a + 1) > 5))",
            ],
        ),
        (
            "select count(*) from s where (s.ar)[1] = 'x3' and s.a > 5",
            [
                "Aggregate  (cost=7.50..7.51 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..7.50 rows=1 width=0)",
                "        Filter: ((a > 5) AND (ar[1] = 'x3'::text))",
            ],
        ),
        (
            "select * from s where ar[1] > 'x5'",
            [
                "Seq Scan on s  (cost=0.00..6.75 rows=100 width=52)",
                "  Filter: (ar[1] > 'x5'::text)",
            ],
        ),
        (
            "select * from s where ar[1] is null",
            [
                "Seq Scan on s  (cost=0.00..6.00 rows=2 width=52)",
                "  Filter: (ar[1] IS NULL)",
            ],
        ),
        (
            "select count(*) from s where ar[1] = 'x3'",
            [
                "Aggregate  (cost=6.75..6.76 rows=1 width=8)",
                "  ->  Seq Scan on s  (cost=0.00..6.75 rows=2 width=0)",
                "        Filter: (ar[1] = 'x3'::text)",
            ],
        ),
        (
            "select count(*) from e left join s on e.a = s.a where s.ar[1] = 'x3'",
            [
                "Aggregate  (cost=35.26..35.27 rows=1 width=8)",
                "  ->  Hash Left Join  (cost=9.75..35.25 rows=5 width=0)",
                "        Hash Cond: (e.a = s.a)",
                "        Filter: (s.ar[1] = 'x3'::text)",
                "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
                "        ->  Hash  (cost=6.00..6.00 rows=300 width=33)",
                "              ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=33)",
            ],
        ),
    ],
)
def test_explain_prices_a_subscript(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """A SubscriptingRef costs nothing of its own over its array and its
    bounds (`cost_qual_eval`), an element or a slice compared with no
    statistics takes the defaults, an array's `=` is `anyarray`'s, `||`
    with an array is one `array_cat` / `array_append` / `array_prepend`
    call, and `order_qual_clauses` runs the cheaper qual first. Each plan
    is a private PostgreSQL 15.20 cluster's (2026-12-24)."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1611")
@pytest.mark.parametrize(
    "query, count",
    [
        ("select count(*) from s where (ar || b)[2] is null", 120),
        ("select count(*) from s where (b || ar)[1] = 'v1'", 34),
        ("select count(*) from s where (ar || array['q'])[2] = 'q' and a > 100", 187),
        ("select count(*) from s where ar[1] like 'x1%'", 84),
        ("select count(*) from s where (s.ar)[1] = 'x3'", 1),
        ("select count(*) from s where (s.ar)[1] = 'x3' and s.a > 5", 1),
        ("select count(*) from s where ar[1] = 'x3'", 1),
        ("select count(*) from e left join s on e.a = s.a where s.ar[1] = 'x3'", 1),
    ],
)
def test_a_subscripts_filter_keeps_its_rows(
    query: str, count: int, conn: psycopg.Connection
) -> None:
    """The counts a private PostgreSQL 15.20 cluster gives."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert answer[1][0][0] == count


@pytest.mark.backlog_fixed("RP-1611")
def test_a_null_array_beside_its_element_is_appended_to(conn: psycopg.Connection) -> None:
    """`array_append` / `array_prepend` take a NULL array as empty: `'p' ||
    null::text[]` is `{p}` on PostgreSQL 15.20, where this server answered
    NULL (found by RP-1611's probes)."""
    answer = pg_answer(
        conn,
        "select ('p'::text || null::text[])::text, (null::text[] || 'p'::text)::text,"
        " (null::text[] || null::text)::text, (array['a'] || null::text[])::text,"
        " (null::int[] || 3)::text, (4 || null::int[])::text",
    )
    assert answer[0] == "ok", answer
    assert list(answer[1][0]) == ["{p}", "{p}", "{NULL}", "{a}", "{3}", "{4}"]
