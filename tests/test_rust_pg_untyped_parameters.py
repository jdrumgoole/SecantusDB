"""An untyped parameter takes its type from its context, not from its spelling.

A driver may send a string without a type (psycopg does, for every `str`), and
PostgreSQL then reads it as a literal of type `unknown`: `phone = $1` with
`5551234` compares text. The Rust server read a parameter written as a number
as a number, so that comparison matched no row, an enum column refused the
value (0A000) and a boolean column took `2`. Measured 2026-12-29 on
secantusd-pg 0.1.0-beta.22 against PostgreSQL 15.20.

Each type is a column, and each statement puts the parameter in a different
place. PostgreSQL's answers are in `data/pg_untyped_parameters.json`; to
record them again, run this file with a connection string to a PostgreSQL 15
whose `untyped` database may be dropped:

    python -m tests.test_rust_pg_untyped_parameters "host=... user=postgres"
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

RECORDED = Path(__file__).with_name("data") / "pg_untyped_parameters.json"

TYPES = {
    "text": ["007", "42", "1.5", "1e5"],
    "varchar(5)": ["42", "1.50"],
    "char(4)": ["42"],
    "name": ["42"],
    '"char"': ["4", "42"],
    "bytea": ["42"],
    "boolean": ["1", "0", "2"],
    "date": ["20240102", "20240230"],
    "timestamp": ["20240102"],
    "timestamptz": ["20240102"],
    "time": ["1230", "123456"],
    "interval": ["5", "1.5"],
    "bit(3)": ["101", "5"],
    "varbit": ["101"],
    "money": ["12", "12.345"],
    "json": ["42", "1.0"],
    "jsonb": ["42", "1.0", "1e5"],
    "inet": ["10"],
    "cidr": ["10"],
    "macaddr": ["42"],
    "uuid": ["42"],
    "pg_lsn": ["42"],
    "int4range": ["42"],
    "tsvector": ["42"],
    "tsquery": ["42"],
    "regclass": ["42"],
    "oid": ["42"],
    "smallint": ["42", "99999", "1.5"],
    "integer": ["42", "-7", "1.5", "99999999999"],
    "bigint": ["42", "1.5"],
    "real": ["1.1", "42", "1e40"],
    "float8": ["42", "1e10"],
    "numeric(5,2)": ["1.234", "42", "12345"],
    "level": ["1", "7"],
    "level[]": ["42"],
    "digits": ["42"],
    "over5": ["42", "3"],
}

STATEMENTS = {
    "insert": ("insert into t values (%s, 1) returning c::text", 1),
    "cast": ("select %s::{type}::text", 1),
    "=": ("select count(*) from t where c = %s", 1),
    "flipped =": ("select count(*) from t where %s = t.c", 1),
    "<": ("select count(*) from t where c < %s", 1),
    ">=": ("select count(*) from t where c >= %s", 1),
    "between": ("select count(*) from t where c between %s and %s", 2),
    "in": ("select count(*) from t where c in (%s, %s)", 2),
    "join": ("select count(*) from t a join t b on a.c = b.c and b.c = %s", 1),
    "exists": ("select i from t where exists (select 1 from t u where u.c = %s)", 1),
    "update": ("update t set c = %s returning c::text", 1),
    "coalesce": ("select coalesce(c, %s)::text from t", 1),
    "case": ("select (case when i = 2 then c else %s end)::text from t", 1),
    "insert select": ("insert into t select %s, i from t returning c::text", 1),
    "delete": ("delete from t where c = %s", 1),
}

# Where nothing types it, and where an integer is asked for.
LOOSE = [
    ("select %s", ["42"]),
    ("select pg_typeof(%s)", ["42"]),
    ("select %s || 'x'", ["42"]),
    ("select %s + 1", ["42"]),
    ("select 1.5 * %s", ["42"]),
    ("select length(%s)", ["0042"]),
    ("select upper(%s)", ["42"]),
    ("select abs(%s)", ["42"]),
    ("select concat('a', %s::text)", ["42"]),
    ("select i from generate_series(1, 5) i limit %s", ["2"]),
    ("select i from generate_series(1, 5) i limit 2 offset %s", ["2"]),
    ("select i from generate_series(1, %s) i", ["3"]),
    ("select substr('abcdef', %s, %s)", ["2", "3"]),
    ("select repeat('ab', %s)", ["2"]),
    ("select '{\"a\": [7]}'::jsonb -> 'a' -> %s", ["0"]),
    ("select '{\"0\": 7}'::jsonb ->> %s", ["0"]),
    ("select interval '1 day' * %s", ["3"]),
    ("select date '2024-01-01' + %s", ["3"]),
    ("select (array[1, 2, 3])[%s]", ["2"]),
    ("select %s = any(array[1, 2, 3])", ["2"]),
    ("select %s = any(array['1', '2'])", ["2"]),
    ("select '42' like %s", ["42"]),
    ("select 'a42' ~ %s", ["42"]),
    ("select nullif(%s, '42')", ["42"]),
    ("select greatest(%s, 5)", ["42"]),
    ("select %s is null", ["42"]),
    ("select * from (values (%s), ('a')) v", ["42"]),
    ("select * from (values (%s), (7)) v", ["42"]),
    ("select %s union select 'a' order by 1", ["42"]),
    ("select string_agg(x, %s) from (values ('a'), ('b')) v(x)", ["42"]),
    ("select sum(i) from generate_series(1, 5) i having sum(i) > %s", ["10"]),
    ("select to_char(date '2024-01-02', %s)", ["42"]),
    ("select set_config('application_name', %s, false)", ["42"]),
    ("select jsonb_build_object('a', %s::text)", ["42"]),
]


# What a driver asks the catalogs, whose parameters it sends as the server
# describes them: tokio-postgres reads a type it does not know with the first.
CATALOG = [
    "select t.typname, t.typtype, t.typelem, r.rngsubtype, t.typbasetype, n.nspname, t.typrelid"
    " from pg_catalog.pg_type t left outer join pg_catalog.pg_range r on r.rngtypid = t.oid"
    " inner join pg_catalog.pg_namespace n on t.typnamespace = n.oid where t.oid = $1",
    "select attname, atttypid from pg_catalog.pg_attribute where attrelid = $1"
    " and not attisdropped and attnum > 0 order by attnum",
    "select enumlabel from pg_catalog.pg_enum where enumtypid = $1 order by enumsortorder",
    "select typname from pg_type where typname = $1 and typlen = $2 and typbyval = $3",
    "select c.oid from pg_catalog.pg_class c join pg_catalog.pg_namespace n"
    " on n.oid = c.relnamespace where c.relname = $1 and n.nspname = $2 and c.relkind = $3",
    "select conname from pg_catalog.pg_constraint where conrelid = $1 and contype = $2",
    "select column_name from information_schema.columns where table_name = $1"
    " and ordinal_position = $2",
    "select indexrelid from pg_catalog.pg_index where indrelid = $1 and indisprimary = $2",
]


def _described(conn: Any, sql: str) -> list[int]:
    conn.pgconn.prepare(b"d", sql.encode())
    described = conn.pgconn.describe_prepared(b"d")
    assert not described.error_message, described.error_message
    kinds = [described.param_type(i) for i in range(described.nparams)]
    conn.execute("deallocate d")
    return kinds


def _answer(conn: Any, sql: str, params: list[str], prepare: bool) -> list[Any]:
    try:
        cur = conn.execute(sql, params, prepare=prepare)
        rows = (
            [[str(v) if v is not None else None for v in r] for r in cur] if cur.description else []
        )
        return [cur.statusmessage, sorted(rows, key=str)]
    except psycopg.Error as e:
        return [e.sqlstate, str(e).split("\n")[0]]


def _setup(conn: Any) -> None:
    conn.execute("create type level as enum ('1', '2', 'low')")
    conn.execute("create domain digits as text")
    conn.execute("create domain over5 as int check (value > 5)")


def _answers(conn: Any, type_name: str, value: str) -> dict[str, list[Any]]:
    out = {}
    for name, (sql, n) in STATEMENTS.items():
        # Each on a table of its own row, which the INSERT may have refused.
        conn.execute("drop table if exists t")
        conn.execute(f"create table t (c {type_name}, i int)")
        if name != "insert":
            _answer(conn, f"insert into t values ('{value}', 1)", [], False)
        out[name] = _answer(
            conn, sql.replace("{type}", type_name), [value] * n, name in ("=", "in")
        )
    return out


@pytest.fixture(scope="module")
def conn(tmp_path_factory: pytest.TempPathFactory) -> Any:
    with _Server(tmp_path_factory.mktemp("untyped")) as server, server.connect() as c:
        c.autocommit = True
        _setup(c)
        yield c


@pytest.mark.parametrize(
    ("type_name", "value"), [(t, v) for t, values in TYPES.items() for v in values]
)
def test_an_untyped_parameter_takes_the_type_of_its_column(
    conn: Any, type_name: str, value: str
) -> None:
    recorded = json.loads(RECORDED.read_text())["columns"][f"{type_name} {value}"]
    assert _answers(conn, type_name, value) == recorded


@pytest.mark.parametrize(("sql", "params"), LOOSE)
def test_an_untyped_parameter_elsewhere_is_an_unknown_literal(
    conn: Any, sql: str, params: list[str]
) -> None:
    recorded = json.loads(RECORDED.read_text())["loose"][sql]
    assert _answer(conn, sql, params, False) == recorded


@pytest.mark.parametrize("sql", CATALOG)
def test_a_parameter_of_a_catalog_query_is_described_with_its_column(conn: Any, sql: str) -> None:
    assert _described(conn, sql) == json.loads(RECORDED.read_text())["catalog"][sql]


def _record(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as admin:
        admin.execute("drop database if exists untyped")
        admin.execute("create database untyped")
        with psycopg.connect(dsn, dbname="untyped", autocommit=True) as c:
            _setup(c)
            found = {
                "version": c.execute("show server_version").fetchone()[0],
                "columns": {f"{t} {v}": _answers(c, t, v) for t, vs in TYPES.items() for v in vs},
                "loose": {sql: _answer(c, sql, params, False) for sql, params in LOOSE},
                "catalog": {sql: _described(c, sql) for sql in CATALOG},
            }
        admin.execute("drop database untyped")
    RECORDED.write_text(json.dumps(found, indent=1, ensure_ascii=False) + "\n")


if __name__ == "__main__":
    _record(sys.argv[1])
