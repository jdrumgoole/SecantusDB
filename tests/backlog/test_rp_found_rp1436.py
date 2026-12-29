"""Gap tests for what RP-1436 (a hash partition key hashes under its
nondeterministic collation) found. Every answer was measured on PostgreSQL
15.20 (ICU 79), on a private cluster."""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_CI = "create collation ci1436 (provider = icu, locale = 'und-u-ks-level2', deterministic = false)"
_RESET = ["drop table if exists h1436", "drop collation if exists ci1436"]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _run(dsn: str, statements: list[str]) -> list[object]:
    """Each statement's rows, status, or error: its SQLSTATE and message."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set client_min_messages = error")
        for q in _RESET:
            c.execute(q)
        try:
            for q in statements:
                try:
                    cur = c.execute(q)
                except psycopg.Error as e:
                    out.append((e.sqlstate, e.diag.message_primary))
                    continue
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
        finally:
            for q in _RESET:
                c.execute(q)
    return out


def _hash_index(collate: str) -> list[str]:
    return [
        _CI,
        f"create table h1436 (t text {collate})",
        "create index h1436_t on h1436 using hash (t)",
        "insert into h1436 select 'v' || g from generate_series(1, 2000) g",
        "insert into h1436 values ('a')",
        "analyze h1436",
        "explain (costs off) select t from h1436 where t = 'A'",
        "select t from h1436 where t = 'A'",
    ]


@pytest.mark.backlog_fixed("RP-1836")
def test_the_hash_functions_hash_under_a_nondeterministic_collation(dsn: str) -> None:
    """`hashtext` and `hashbpchar` take the call's collation
    (`PG_GET_COLLATION`) and hash ICU's sort key under a nondeterministic
    one, as a hash partition key does; they used to hash the bytes."""
    assert _run(
        dsn,
        [
            _CI,
            "select hashtext('A' collate ci1436) = hashtext('a' collate ci1436),"
            " hashtextextended('A' collate ci1436, 0),"
            " hashbpchar('A'::char(3) collate ci1436) = hashbpchar('a'::char(3) collate ci1436)",
        ],
    ) == ["CREATE COLLATION", [(True, 6114878613555879726, True)]]


@pytest.mark.backlog_fixed("RP-1837")
def test_a_hash_index_scan_is_never_index_only(dsn: str) -> None:
    """A hash index returns no tuples (`amcanreturn` is NULL), so the plan
    is an Index Scan; here it is an Index Only Scan."""
    answer = _run(dsn, _hash_index(""))
    assert answer[-2:] == [
        [("Index Scan using h1436_t on h1436",), ("  Index Cond: (t = 'A'::text)",)],
        [],
    ]


@pytest.mark.backlog_fixed("RP-1838")
def test_a_hash_index_serves_a_nondeterministic_collation(dsn: str) -> None:
    """The index hashes under the column's collation, so `t = 'A'` reads it
    and finds `'a'`; here the plan is a Seq Scan priced at nothing."""
    answer = _run(dsn, _hash_index("collate ci1436"))
    assert answer[-2:] == [
        [("Index Scan using h1436_t on h1436",), ("  Index Cond: (t = 'A'::text)",)],
        [("a",)],
    ]
