"""An expression over an aggregate computes in the aggregate's own type.

`sum()` of a `bigint` is a `numeric` in PostgreSQL, so `sum(b) / 2` keeps its
fraction. The Rust server typed the column so but carried an integer, and
divided integers: 3 for 3.5, wherever the sum was used again. The same sweep
found `sum()` and `avg()` of a `time` answering 0 and NULL, `max(ts) - min(ts)`
refused, an enum's `greatest(max(e), min(e))` picked by spelling, and `concat`
of an array printing the server's own notation. Measured 2026-12-29 on
secantusd-pg 0.1.0-beta.22 against PostgreSQL 15.20.

Every expression runs over a column of every type, plain, grouped and in a
HAVING. PostgreSQL's answers -- the result's type and text, or the SQLSTATE --
are in `data/pg_aggregate_expressions.json`; to record them again, run this
file with a connection string to a PostgreSQL 15 whose `aggregates` database
may be dropped:

    python -m tests.test_rust_pg_aggregate_expressions "host=... user=postgres"
"""

from __future__ import annotations

import json
import sys
from pathlib import Path
from typing import Any

import pytest

from tests.test_rust_pgserver_slice import BINARY, _Server

psycopg = pytest.importorskip("psycopg")

pytestmark = pytest.mark.skipif(not BINARY.exists(), reason="secantusd-pg not built")

RECORDED = Path(__file__).with_name("data") / "pg_aggregate_expressions.json"

# A column's type, and two values of it.
TYPES = {
    "int": ("1", "5"),
    "bigint": ("1", "5"),
    "int2": ("1", "5"),
    "numeric(9,3)": ("1.5", "2.25"),
    "float8": ("1.5", "2.25"),
    "real": ("1.5", "2.25"),
    "bool": ("true", "false"),
    "text": ("a", "b"),
    "varchar(9)": ("a", "b"),
    "char(5)": ("a", "b"),
    "date": ("2023-01-05", "2024-02-29"),
    "timestamp": ("2023-01-05 01:02:03.000456", "2024-02-29"),
    "timestamptz": ("2023-01-05 01:02:03.000456+00", "2024-02-29"),
    "time": ("01:02", "03:04"),
    "timetz": ("01:02+01", "03:04+00"),
    "interval": ("1 day", "2 mons"),
    "uuid": ("00000000-0000-0000-0000-000000000001", "00000000-0000-0000-0000-000000000002"),
    "int[]": ("{1}", "{2,3}"),
    "text[]": ("{a}", "{b,c}"),
    "jsonb": ("1", '{"a":1}'),
    "inet": ("10.0.0.1", "10.0.0.9"),
    "money": ("1", "2"),
    "oid": ("1", "2"),
    "int4range": ("[1,2)", "[2,5)"),
    "bytea": ("a", "b"),
    "en": ("lo", "hi"),
    "dom": ("7", "9"),
}

EXPRESSIONS = [
    "max(c)-min(c)",
    "max(c)+min(c)",
    "max(c)||'x'",
    "max(c)::text",
    "greatest(max(c),min(c))",
    "coalesce(max(c),min(c))",
    "nullif(max(c),min(c))",
    "max(c)=min(c)",
    "max(c)>min(c) and true",
    "sum(c)",
    "sum(c)*2",
    "sum(c)/count(*)",
    "avg(c)+1",
    "avg(c)-avg(c)",
    "-max(c)",
    "-sum(c)",
    "max(c)+1",
    "max(c)-1",
    "max(c)+interval '1 day'",
    "max(c)-interval '1 day'",
    "(max(c)-min(c))::text",
    "(max(c)-min(c))/2",
    "(max(c)-min(c))*2",
    "extract(epoch from max(c))",
    "extract(epoch from max(c)-min(c))",
    "date_trunc('month',max(c))",
    "age(max(c),min(c))",
    "array_agg(c order by c)||array_agg(c order by c)",
    "(array_agg(c order by c))[1]",
    "array_length(array_agg(c),1)+1",
    "case when count(*)>1 then max(c) else min(c) end",
    "case when count(*)>1 then max(c)-min(c) end",
    "string_agg(c::text,',' order by c::text)||'!'",
    "count(distinct c)+1",
    "max(c)::date - min(c)::date",
    "now()-max(c) > interval '1 s'",
    "current_date-max(c) > 1",
    "max(c) in (min(c),max(c))",
    "max(c) is null",
    "max(c) between min(c) and max(c)",
    "round(avg(c),2)",
    "abs(max(c)-min(c))",
    "to_char(max(c),'YYYY-MM')",
    "min(c)*1.5",
    "max(c) filter (where false)",
    "jsonb_build_object('a',max(c))",
    "row(max(c),1)",
    "concat(max(c),'-',min(c))",
    "length(max(c))+1",
    "upper(max(c))||min(c)",
    "max(c - c)",
    "max(c)-(select min(c) from t)",
    "sum(c-c)",
]

# Where a sum of a bigint is used again: each once divided integers.
SUMS = [
    "select sum(b) / 2 from s",
    "select sum(b) / count(*) from s",
    "select t / 2 from (select sum(b) t from s) q",
    "with q as (select sum(b) t from s) select t / 2, t % 2 from q",
    "select t / 2 from v",
    "select sum(b) over () / 2 from s",
    "select sum(b) over (order by b) / 2 from s",
    "select sum(sum(b)) over () / 2 from s",
    "select (select sum(b) from s) / 2",
    "select g from s group by g having sum(b) / count(*) > 2.1",
    "select q.t / 2 from (select g, sum(b) t from s group by g) q join s on s.g = q.g",
    "select sum(distinct b) / 2, sum(b) filter (where b > 1) / 4 from s",
    "select sum(b) / 2 from s union all select 1",
    "select half()",
    "select sum(i::bigint) / 2 from generate_series(1, 2) i",
    "select sum(i) / 2 from generate_series(1, 2) i",
    "select sum(n) / 2, sum(b)::int / 2, to_json(sum(b)) from s",
]


def _setup(conn: Any) -> None:
    conn.execute("set timezone = 'UTC'")
    conn.execute("create type en as enum ('lo', 'hi')")
    conn.execute("create domain dom as int check (value > 5)")
    conn.execute("create table s (g int, b bigint, n int)")
    conn.execute("insert into s values (1, 1, 1), (1, 2, 2), (1, 4, 4)")
    conn.execute("create view v as select sum(b) t from s")
    conn.execute(
        "create function half() returns text language plpgsql as "
        "$$ declare t numeric; begin select sum(b) into t from s; return t / 2; end $$"
    )


# What the server said of each statement it last refused: the recorded answers
# hold the SQLSTATE alone, which does not say which check refused it.
_REFUSALS: dict[str, str] = {}


def _answer(conn: Any, sql: str) -> list[Any]:
    _REFUSALS.pop(sql, None)
    try:
        cur = conn.execute(sql)
    except psycopg.Error as e:
        _REFUSALS[sql] = str(e)
        return [e.sqlstate]
    # A user's type has a number of its own on each server.
    kinds = [d.type_code if d.type_code < 16384 else "user" for d in cur.description]
    rows = [
        [None if v is None else v.decode() for v in map(cur.pgresult.get_value, [i] * n, range(n))]
        for n in [len(kinds)]
        for i in range(cur.rowcount)
    ]
    return [kinds, rows]


def _answers(conn: Any, type_name: str) -> dict[str, list[Any]]:
    a, b = TYPES[type_name]
    conn.execute("drop table if exists t")
    conn.execute(f"create table t (g int, c {type_name})")
    conn.execute(f"insert into t values (1, '{a}'), (1, '{b}'), (2, '{a}'), (3, null)")
    out = {}
    for e in EXPRESSIONS:
        out[e] = _answer(conn, f"select {e} from t")
        out[f"grouped {e}"] = _answer(conn, f"select g, {e} from t group by g order by g")
        out[f"having {e}"] = _answer(
            conn, f"select g from t group by g having ({e}) is not null order by g"
        )
    return out


@pytest.fixture(scope="module")
def conn(tmp_path_factory: pytest.TempPathFactory) -> Any:
    with _Server(tmp_path_factory.mktemp("aggregates")) as server, server.connect() as c:
        c.autocommit = True
        # The same statements are asked of a table made anew with each type. A
        # statement psycopg has prepared by its fifth run is then refused, here
        # as by PostgreSQL ("cached plan must not change result type"):
        # psycopg 3.3.4 keeps what it prepared across the DROP.
        c.prepare_threshold = None
        _setup(c)
        yield c


@pytest.mark.parametrize("type_name", TYPES)
def test_an_expression_over_aggregates_answers_as_postgresql_does(
    conn: Any, type_name: str
) -> None:
    recorded = json.loads(RECORDED.read_text())["types"][type_name]
    found = _answers(conn, type_name)
    wrong = {k: (v, recorded[k]) for k, v in found.items() if v != recorded[k]}
    assert not wrong, _REFUSALS
    assert found == recorded


@pytest.mark.parametrize("sql", SUMS)
def test_a_sum_of_a_bigint_is_a_numeric_wherever_it_is_used(conn: Any, sql: str) -> None:
    assert _answer(conn, sql) == json.loads(RECORDED.read_text())["sums"][sql], _REFUSALS.get(sql)


def _record(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as admin:
        admin.execute("drop database if exists aggregates")
        admin.execute("create database aggregates")
        with psycopg.connect(dsn, dbname="aggregates", autocommit=True) as c:
            _setup(c)
            found = {
                "version": c.execute("show server_version").fetchone()[0],
                "types": {t: _answers(c, t) for t in TYPES},
                "sums": {sql: _answer(c, sql) for sql in SUMS},
            }
        admin.execute("drop database aggregates")
    RECORDED.write_text(json.dumps(found, ensure_ascii=False).replace("], ", "],\n") + "\n")


if __name__ == "__main__":
    _record(sys.argv[1])
