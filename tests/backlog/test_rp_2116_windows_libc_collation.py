"""RP-2116: on Windows, a libc collation is ordered by `_wcscoll_l`.

PostgreSQL 15 imports no libc collations on Windows, so a store made there
has none; one made on Linux or macOS keeps the ones it imported, as a moved
cluster keeps its catalog, and the Windows CRT opens their UTF-8 names
(`en_US.utf8`). PostgreSQL then compares under them with `_wcscoll_l`
(`varstr_cmp`'s WIN32 branch), which is `CompareStringEx(SORT_STRINGSORT)`.
No Windows sort key reproduces that order, and this server orders by keys,
so it refuses with 0A000 for now.

The expected order was measured on PostgreSQL 14.24 for Windows (the
`varstr_cmp` WIN32 branch is the same in 15), on a private `initdb -E UTF8
--locale=C` cluster, Windows 11, 2026-12-11:

    CREATE COLLATION w (locale = 'en_US.utf8');
    SELECT x FROM (VALUES ...) v(x) ORDER BY x COLLATE w;

The store's imported collation is seeded the way a Linux host's import
would have written it, through `secantusd-mdb` on the same store (a
hand-off, never at once).
"""

from __future__ import annotations

import contextlib
from pathlib import Path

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


@pytest.mark.backlog("RP-2116")
def test_a_moved_libc_collation_orders_as_wcscoll_l_on_windows(tmp_path: Path) -> None:
    only_on("win32", why="PostgreSQL's Windows build compares libc collations with _wcscoll_l")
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
    values = ", ".join("('" + w.replace("'", "''") + "')" for w in WORDS)
    with _Server(home) as server, server.connect() as conn:
        got = pg_answer(
            conn,
            f'SELECT x FROM (VALUES {values}) v(x) ORDER BY x COLLATE "en_US.utf8"',
        )
    assert got == ("ok", [(w,) for w in POSTGRES_ON_WINDOWS])
