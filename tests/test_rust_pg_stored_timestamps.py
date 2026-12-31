"""A value is stored the same whichever statement writes it.

A timestamp's microseconds sit in a field beside its date, and a
`timestamptz` is an instant, not a wall clock. `COPY`, a column's default and
an upsert's `excluded` lost the first; `MERGE` read the instant again in the
session's zone, five hours off in New York; and `SET column = DEFAULT` stored
debug text for a `bytea`. Found 2026-12-30 by restoring a dump of
secantusd-pg 0.1.0-beta.23, compared with PostgreSQL 15.

The session is in New York throughout, so a value read as a wall clock is
seen. PostgreSQL's answers are in `data/pg_stored_timestamps.json`; to record
them again, run this file with a connection string to a PostgreSQL 15 whose
`stored` database may be dropped:

    python -m tests.test_rust_pg_stored_timestamps "host=... user=postgres"
"""

from __future__ import annotations

import datetime
import itertools
import json
import sys
from pathlib import Path
from typing import Any

import pytest

from tests.test_rust_pgserver_slice import BINARY, _Server

psycopg = pytest.importorskip("psycopg")

pytestmark = pytest.mark.skipif(not BINARY.exists(), reason="secantusd-pg not built")

RECORDED = Path(__file__).with_name("data") / "pg_stored_timestamps.json"

T = "'2026-01-01 00:00:01.000601+00'"
OLD = "'2020-01-01 00:00:00+00'"
INSTANT = datetime.datetime(2026, 1, 1, 0, 0, 1, 601, tzinfo=datetime.timezone.utc)
TEXT = "2026-01-01 00:00:01.000601+00"
MATCHED = "merge into t using src s on t.d = s.d when matched then update set "
INSERTS = "merge into t using src s on t.d = s.d when not matched then insert "

# A statement is SQL, or `(COPY, data)`; every case leaves a row whose `ts` is
# read back by its microseconds.
WRITES: dict[str, list[Any]] = {
    "insert": [f"insert into t values (1, {T})"],
    "insert select": ["insert into t select d, ts from src"],
    "copy text": [("copy t from stdin", f"1\t{TEXT}\n")],
    "copy csv": [("copy t from stdin (format csv)", f"1,{TEXT}\n")],
    "copy binary": [("copy t from stdin (format binary)", (1, INSTANT))],
    "copy, column default": [
        f"alter table t alter ts set default {T}",
        ("copy t (d) from stdin", "1\n"),
    ],
    "copy, then update": [("copy t from stdin", f"7\t{TEXT}\n"), "update t set d = 1"],
    "column default": [f"alter table t alter ts set default {T}", "insert into t (d) values (1)"],
    "add column default": [
        "alter table t drop ts",
        "insert into t values (1)",
        f"alter table t add ts timestamptz default {T}",
    ],
    "set default": [
        f"alter table t alter ts set default {T}",
        f"insert into t values (1, {OLD})",
        "update t set ts = default",
    ],
    "upsert literal": [
        f"insert into t values (1, {OLD})",
        f"insert into t values (1, {OLD}) on conflict (d) do update set ts = {T}",
    ],
    "upsert excluded": [
        f"insert into t values (1, {OLD})",
        "insert into t select d, ts from src on conflict (d) do update set ts = excluded.ts",
    ],
    "upsert excluded, whole millisecond": [
        f"insert into t values (1, {T})",
        f"insert into t values (1, {OLD}) on conflict (d) do update set ts = excluded.ts",
    ],
    "upsert excluded in where": [
        f"insert into t values (1, {OLD})",
        f"insert into t values (1, {T}) on conflict (d) do update set ts = {T}"
        f" where excluded.ts = {T}",
    ],
    "upsert excluded key": [
        "alter table t drop constraint t_pkey, add primary key (ts), add w timestamptz",
        f"insert into t values (1, {T})",
        f"insert into t values (1, {T}) on conflict (ts) do update set w = excluded.ts",
    ],
    "upsert excluded key member": [
        "alter table t drop constraint t_pkey, add primary key (d, ts), add w timestamptz",
        f"insert into t values (1, {T})",
        f"insert into t values (1, {T}) on conflict (d, ts) do update set w = excluded.ts",
    ],
    "upsert default": [
        f"alter table t alter ts set default {T}",
        f"insert into t values (1, {OLD})",
        f"insert into t values (1, {OLD}) on conflict (d) do update set ts = default",
    ],
    "merge update, literal": [f"insert into t values (1, {OLD})", f"{MATCHED} ts = {T}"],
    "merge update, column": [f"insert into t values (1, {OLD})", f"{MATCHED} ts = s.ts"],
    "merge update, cast": [f"insert into t values (1, {OLD})", f"{MATCHED} ts = {T}::timestamptz"],
    "merge update, expression": [
        f"insert into t values (1, {OLD})",
        f"{MATCHED} ts = s.ts + interval '1 hour' - interval '1 hour'",
    ],
    "merge update, default": [
        f"alter table t alter ts set default {T}",
        f"insert into t values (1, {OLD})",
        f"{MATCHED} ts = default",
    ],
    "merge insert, column": [f"{INSERTS} values (s.d, s.ts)"],
    "merge insert, cast": [f"{INSERTS} values (s.d, {T}::timestamptz)"],
    "merge to a timestamp": [
        "alter table t add w timestamp",
        f"insert into t values (1, {T})",
        f"{MATCHED} w = s.ts",
    ],
    "merge from a timestamp": [
        f"insert into t values (1, {OLD})",
        f"{MATCHED} ts = {T}::timestamptz::timestamp",
    ],
    "merge to text and date": [
        "alter table t add w text, add x date",
        f"insert into t values (1, {T})",
        f"{MATCHED} w = s.ts, x = s.ts",
    ],
    "merge by a timestamptz key": [
        "alter table t drop constraint t_pkey, add primary key (ts), add w int",
        f"insert into t values (1, {T}), (2, {OLD})",
        "merge into t using src s on t.ts = s.ts when matched then update set w = 5",
    ],
    "merge without a key": [
        "alter table t drop constraint t_pkey, add w int",
        f"insert into t values (1, {T}), (2, {OLD})",
        "merge into t using src s on t.ts = s.ts when matched then update set w = 5",
    ],
    "merge deletes by a timestamptz key": [
        "alter table t drop constraint t_pkey, add primary key (ts)",
        f"insert into t values (1, {T}), (2, {OLD})",
        "merge into t using src s on t.ts = s.ts when matched then delete",
    ],
}

READS = [
    f"select d from t where ts = {T}",
    f"select d from t where d = 1 and ts = {T}",
    "select d from t where ts > '2026-01-01 00:00+00' and ts < '2026-01-02 00:00+00'",
    "select * from t",
]

DEFAULTS = {
    "timestamptz": TEXT,
    "timestamptz(3)": "2026-01-01 00:00:01.123456+00",
    "timestamp": "2026-01-01 00:00:01.000601",
    "date": "2026-01-01",
    "timetz": "09:00:00.5+01",
    "interval": "1 day 2 hours",
    "numeric(4,1)": "1.25",
    "float8": "NaN",
    "bool": "t",
    "bytea": r"\x00ff",
    "jsonb": '{"b": 1, "a": 2}',
    "bit(4)": "1010",
    "char(5)": "ab",
    "text": "it's",
    "money": "$1.50",
    "int4range": "[1,5]",
    "tstzrange": f"[{TEXT},)",
    "text[]": '{a,"b c",NULL}',
    "timestamptz[]": f'{{"{TEXT}"}}',
    "pg_lsn": "0/16B3748",
    "point": "(1,2)",
    "box": "(1,2),(0,0)",
}

FIELDS = """1 year|2 mon|1-2|3 weeks|4 days|5 hours|6 min|7 sec|8.5 sec|9 ms|10 us
|2:03|2:03:04|-2:03:04.5|3|-4|1.5 days|1d|2h""".replace("\n", "").split("|")
INTERVALS = [
    *(" ".join(pair) for pair in itertools.product(FIELDS, FIELDS)),
    "1-2 3 4:05:06",
    "+1 -2:00:00",
    "-1-2 -3 -4:05:06",
    "1 day 2 3:00:00",
    "2 weeks 3 4:00",
    "1 2:00:00 ago",
    "4 5 6:00",
]


def _run(conn: Any, sql: Any) -> list[Any]:
    try:
        if isinstance(sql, tuple):
            with conn.cursor() as cur:
                with cur.copy(sql[0]) as copy:
                    if isinstance(sql[1], str):
                        copy.write(sql[1])
                    else:
                        copy.set_types(["int4", "timestamptz"])
                        copy.write_row(sql[1])
                return [cur.statusmessage]
        cur = conn.execute(sql)
        rows = [[str(v) for v in r] for r in cur] if cur.description else []
        return [cur.statusmessage, sorted(rows)]
    except psycopg.Error as e:
        return [e.sqlstate, str(e).split("\n")[0]]


def _setup(conn: Any) -> None:
    # A plan kept from the last case's table would refuse this one's (0A000).
    conn.prepare_threshold = None
    conn.execute("set timezone = 'America/New_York'")
    conn.execute("create table src (d int, ts timestamptz)")
    conn.execute(f"insert into src values (1, {T})")


def _written(conn: Any, case: str) -> list[Any]:
    conn.execute("drop table if exists t")
    conn.execute("create table t (d int primary key, ts timestamptz)")
    return [_run(conn, sql) for sql in [*WRITES[case], *READS]]


def _defaulted(conn: Any, type_name: str) -> list[Any]:
    value = DEFAULTS[type_name].replace("'", "''")
    conn.execute("drop table if exists t")
    return [
        _run(conn, sql)
        for sql in (
            f"create table t (d int primary key, v {type_name} default '{value}')",
            "insert into t (d) values (0)",
            "insert into t values (1, null), (2, null), (3, null)",
            "update t set v = default where d = 1",
            "insert into t values (2) on conflict (d) do update set v = default",
            "merge into t using (values (3)) s (a) on t.d = s.a"
            " when matched then update set v = default",
            "select d, v::text from t",
        )
    ]


def _intervals(conn: Any, style: str) -> dict[str, str]:
    out = {}
    conn.execute(f"set intervalstyle = '{style}'")
    for text in INTERVALS:
        try:
            out[text] = conn.execute(f"select '{text}'::interval::text").fetchone()[0]
        except psycopg.Error as e:
            out[text] = e.sqlstate
    conn.execute("reset intervalstyle")
    return out


@pytest.fixture(scope="module")
def conn(tmp_path_factory: pytest.TempPathFactory) -> Any:
    with _Server(tmp_path_factory.mktemp("stored")) as server, server.connect() as c:
        c.autocommit = True
        _setup(c)
        yield c


@pytest.fixture(scope="module")
def recorded() -> Any:
    return json.loads(RECORDED.read_text())


@pytest.mark.parametrize("case", WRITES)
def test_a_timestamp_is_stored_whole_by_every_write(conn: Any, recorded: Any, case: str) -> None:
    assert _written(conn, case) == recorded["writes"][case]


@pytest.mark.parametrize("type_name", DEFAULTS)
def test_set_default_stores_what_an_insert_does(conn: Any, recorded: Any, type_name: str) -> None:
    assert _defaulted(conn, type_name) == recorded["defaults"][type_name]


@pytest.mark.parametrize("style", ["postgres", "sql_standard"])
def test_an_interval_reads_its_fields_as_postgresql(conn: Any, recorded: Any, style: str) -> None:
    ours, theirs = _intervals(conn, style), recorded["intervals"][style]
    assert ours.keys() == theirs.keys()
    assert {k: (v, theirs[k]) for k, v in ours.items() if v != theirs[k]} == {}


def _record(dsn: str) -> None:
    with psycopg.connect(dsn, autocommit=True) as admin:
        admin.execute("drop database if exists stored")
        admin.execute("create database stored")
        with psycopg.connect(dsn, dbname="stored", autocommit=True) as c:
            _setup(c)
            found = {
                "version": c.execute("show server_version").fetchone()[0],
                "writes": {case: _written(c, case) for case in WRITES},
                "defaults": {t: _defaulted(c, t) for t in DEFAULTS},
                "intervals": {s: _intervals(c, s) for s in ("postgres", "sql_standard")},
            }
        admin.execute("drop database stored")
    RECORDED.write_text(json.dumps(found, indent=1, ensure_ascii=False) + "\n")


if __name__ == "__main__":
    _record(sys.argv[1])
