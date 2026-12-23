"""RP-2116: on Windows, a libc collation is ordered by `_wcscoll_l`.

PostgreSQL 15 imports no libc collations on Windows, so a store made there
has none; one made on Linux or macOS keeps the ones it imported, as a moved
cluster keeps its catalog, and the Windows CRT opens their UTF-8 names
(`en_US.utf8`). PostgreSQL then compares under them with `_wcscoll_l`
(`varstr_cmp`'s WIN32 branch), which is `CompareStringEx(SORT_STRINGSORT)`.
No Windows sort key reproduces that order, so under these collations this
server compares: a sort key is the text tagged with its collation
(`__coll_cmp`), which the executor's row comparator hands to `_wcscoll_l`,
and an ordering operator, `min` / `max` and `GREATEST` / `LEAST` call the
same comparison. The uses not taught it yet still refuse by name (0A000):
the last test here is the open remainder of RP-2116.

The expected order was measured on PostgreSQL 14.24 for Windows (the
`varstr_cmp` WIN32 branch is the same in 15), on a private `initdb -E UTF8
--locale=C` cluster, Windows 11, 2026-12-11:

    CREATE COLLATION w (locale = 'en_US.utf8');
    SELECT x FROM (VALUES ...) v(x) ORDER BY x COLLATE w;

and the other shapes on PostgreSQL 15.20 for Windows, same cluster recipe,
2026-12-23.

The store's imported collation is seeded the way a Linux host's import
would have written it, through `secantusd-mdb` on the same store (a
hand-off, never at once).
"""

from __future__ import annotations

import contextlib
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import bson
import pymongo
import pytest

from tests.backlog.conftest import only_on, pg_answer, rust_mongo_server

WORDS = [
    "co-op",
    "coop",
    "ab-",
    "aB",
    "Ab",
    "ab",
    "a-b",
    "a b",
    "it's",
    "its",
    "cote",
    "côte",
    "ab--",
    "-ab",
]

#: PostgreSQL 14.24 on Windows, `ORDER BY x COLLATE "en_US.utf8"`.
POSTGRES_ON_WINDOWS = [
    "-ab",
    "a-b",
    "a b",
    "ab",
    "ab-",
    "ab--",
    "aB",
    "Ab",
    "co-op",
    "coop",
    "cote",
    "côte",
    "it's",
    "its",
]

WHY = "PostgreSQL's Windows build compares libc collations with _wcscoll_l"

C = 'COLLATE "en_US.utf8"'
V = "(VALUES " + ", ".join("('" + w.replace("'", "''") + "')" for w in WORDS) + ") v(x)"


@contextlib.contextmanager
def _moved_store(tmp_path: Path) -> Iterator[Any]:
    """A connection to a store holding `en_US.utf8` as a Linux host's import
    would have written it."""
    from tests.test_rust_pgserver_slice import _Server

    home = tmp_path / "store"
    home.mkdir()
    with _Server(home):
        pass  # a new store: on Windows, no libc collations imported
    with rust_mongo_server(home) as client:
        client["__secantus_pg__"]["system_collations"].insert_one(
            {
                "_id": bson.Int64(12341),
                "name": "en_US.utf8",
                "locale": "en_US.utf8",
                "encoding": 6,
                "version": None,
            }
        )
        # A clean stop: the harness's `terminate()` is TerminateProcess on
        # Windows, a crash the next open would replay.
        with contextlib.suppress(pymongo.errors.ConnectionFailure):
            client.admin.command("shutdown")
    with _Server(home) as server, server.connect() as conn:
        conn.autocommit = True
        yield conn


@pytest.mark.backlog_fixed("RP-2116")
def test_a_moved_libc_collation_orders_as_wcscoll_l_on_windows(tmp_path: Path) -> None:
    """ORDER BY under a moved libc collation was refused (0A000)."""
    only_on("win32", why=WHY)
    with _moved_store(tmp_path) as conn:
        got = pg_answer(conn, f"SELECT x FROM {V} ORDER BY x {C}")
    assert got == ("ok", [(w,) for w in POSTGRES_ON_WINDOWS])


#: PostgreSQL 15.20 on Windows; each was refused (0A000) before.
COMPARED = [
    (
        f"SELECT x FROM {V} ORDER BY x {C} DESC LIMIT 3",
        [("its",), ("it's",), ("côte",)],
    ),
    (
        f"SELECT 'ab-' < 'aB' {C}, 'co-op' < 'coop' {C}, 'aB' >= 'Ab' {C}, NULL < 'a' {C}",
        [(True, True, False, None)],
    ),
    (
        f"SELECT x FROM {V} WHERE x {C} BETWEEN 'ab' AND 'Ab' ORDER BY x {C}",
        [("ab",), ("ab-",), ("ab--",), ("aB",), ("Ab",)],
    ),
    (f"SELECT min(x {C}), max(x {C}) FROM {V}", [("-ab", "its")]),
    (f"SELECT min(x {C}), max(x {C}) FROM {V} WHERE x IS NULL", [(None, None)]),
    (f"SELECT max(x {C}) FILTER (WHERE x < 'b' {C}) FROM {V}", [("Ab",)]),
    (
        f"SELECT greatest('ab-', 'aB' {C}), least('coop', 'co-op' {C}), greatest(NULL, 'a' {C})",
        [("aB", "co-op", "a")],
    ),
    (
        f"SELECT string_agg(x, ',' ORDER BY x {C} DESC) FROM {V}",
        [("its,it's,côte,cote,coop,co-op,Ab,aB,ab--,ab-,ab,a b,a-b,-ab",)],
    ),
    (
        f"SELECT x, row_number() OVER (ORDER BY x {C}) FROM {V} ORDER BY 2 LIMIT 4",
        [("-ab", 1), ("a-b", 2), ("a b", 3), ("ab", 4)],
    ),
    (
        f"SELECT x, max(x {C}) OVER (ORDER BY x {C} ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)"
        f" FROM {V} ORDER BY x {C} LIMIT 3",
        [("-ab", "-ab"), ("a-b", "a-b"), ("a b", "a b")],
    ),
    (
        f"SELECT ARRAY['ab-'] < ARRAY['aB'] {C}, ARRAY['ab-', 'x'] = ARRAY['ab-', 'x'] {C},"
        f" ARRAY['ab-', NULL] < ARRAY['ab-', 'a'] {C}, ARRAY['a'] < ARRAY['a', 'b'] {C}",
        [(True, True, False, True)],
    ),
    (
        f"SELECT DISTINCT ON (x {C}) x FROM {V} ORDER BY x {C} LIMIT 4",
        [("-ab",), ("a-b",), ("a b",), ("ab",)],
    ),
]


@pytest.mark.backlog_fixed("RP-2116")
@pytest.mark.parametrize(("sql", "rows"), COMPARED, ids=range(len(COMPARED)))
def test_a_moved_libc_collation_compares_as_wcscoll_l_on_windows(
    tmp_path: Path, sql: str, rows: list
) -> None:
    """An ordering operator, `min` / `max`, `GREATEST` / `LEAST`, and a
    sort under an aggregate, a window or a DISTINCT ON were each refused."""
    only_on("win32", why=WHY)
    with _moved_store(tmp_path) as conn:
        assert pg_answer(conn, sql) == ("ok", rows)


@pytest.mark.backlog_fixed("RP-2116")
def test_a_column_of_a_moved_libc_collation_orders_as_wcscoll_l_on_windows(
    tmp_path: Path,
) -> None:
    """A column declared under the collation: its ORDER BY, its ordering
    operators and its extremes, before and after an index and ANALYZE."""
    only_on("win32", why=WHY)
    ordered = [("ab",), ("ab-",), ("aB",), ("Ab",), ("co-op",), ("coop",), (None,)]
    with _moved_store(tmp_path) as conn:
        conn.execute(f"CREATE TABLE t (id int PRIMARY KEY, x text {C})")
        conn.execute(
            "INSERT INTO t VALUES (1, 'co-op'), (2, 'coop'), (3, 'ab-'), (4, 'aB'),"
            " (5, 'Ab'), (6, 'ab'), (7, NULL)"
        )
        for _ in range(2):
            assert pg_answer(conn, "SELECT x FROM t ORDER BY x") == ("ok", ordered)
            assert pg_answer(conn, "SELECT x FROM t WHERE x < 'aB' ORDER BY x DESC") == (
                "ok",
                [("ab-",), ("ab",)],
            )
            assert pg_answer(conn, "SELECT min(x), max(x) FROM t") == ("ok", [("ab", "coop")])
            conn.execute("CREATE INDEX IF NOT EXISTS t_x ON t (x)")
            conn.execute("ANALYZE t")


#: PostgreSQL 15.20 on Windows; still refused here (0A000).
STILL_REFUSED = [
    (
        f"SELECT x, count(*) FROM {V} GROUP BY x ORDER BY x {C} LIMIT 3",
        [("-ab", 1), ("a-b", 1), ("a b", 1)],
    ),
    (f"SELECT ARRAY['ab-'] {C} IN (ARRAY['aB'], ARRAY['ab-'])", [(True,)]),
    (f"SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY x {C}) FROM {V}", [("aB",)]),
]


@pytest.mark.backlog("RP-2116")
def test_every_ordering_use_of_a_moved_libc_collation_compares_on_windows(
    tmp_path: Path,
) -> None:
    only_on("win32", why=WHY)
    with _moved_store(tmp_path) as conn:
        got = [pg_answer(conn, sql) for sql, _ in STILL_REFUSED]
        got.append(pg_answer(conn, f"CREATE TABLE q (x text {C}) PARTITION BY RANGE (x)"))
        got.append(
            pg_answer(conn, "CREATE TABLE q_a PARTITION OF q FOR VALUES FROM (MINVALUE) TO ('aB')")
        )
    assert got == [("ok", rows) for _, rows in STILL_REFUSED] + [
        ("ok", "CREATE TABLE"),
        ("ok", "CREATE TABLE"),
    ]
