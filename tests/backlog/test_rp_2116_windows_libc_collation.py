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
same comparison. A grouped query's ORDER BY sorts the grouped rows in a
query of its own over the grouping, an ordered-set aggregate sorts by the
key and answers from its argument, `IN` over arrays is the OR of its
`array_eq`s, and a partition bound is compared as its tagged text.

The expected order was measured on PostgreSQL 14.24 for Windows (the
`varstr_cmp` WIN32 branch is the same in 15), on a private `initdb -E UTF8
--locale=C` cluster, Windows 11, 2026-12-11:

    CREATE COLLATION w (locale = 'en_US.utf8');
    SELECT x FROM (VALUES ...) v(x) ORDER BY x COLLATE w;

and the other shapes on PostgreSQL 15.20 for Windows, same cluster recipe,
2026-12-23 and 2026-12-24.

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


#: PostgreSQL 15.20 on Windows, 2026-12-24; each was refused (0A000) until
#: the uses RP-2116 left were taught the comparator.
COMPARED_LAST = [
    # A grouped query's ORDER BY.
    (
        f"SELECT x, count(*) FROM {V} GROUP BY x ORDER BY x {C} LIMIT 3",
        [("-ab", 1), ("a-b", 1), ("a b", 1)],
    ),
    (
        f"SELECT x, count(*) FROM {V} GROUP BY x ORDER BY x {C} DESC NULLS LAST LIMIT 3",
        [("its", 1), ("it's", 1), ("côte", 1)],
    ),
    (
        f"SELECT x, count(*) FROM {V} GROUP BY x ORDER BY count(*) DESC, x {C} OFFSET 12",
        [("it's", 1), ("its", 1)],
    ),
    (
        f"SELECT x, count(*) FROM {V} GROUP BY x HAVING x {C} > 'ab' ORDER BY x {C} LIMIT 4",
        [("ab-", 1), ("ab--", 1), ("aB", 1), ("Ab", 1)],
    ),
    (
        f"SELECT lower(x), count(*) FROM {V} GROUP BY lower(x) ORDER BY lower(x) {C} LIMIT 5",
        [("-ab", 1), ("a-b", 1), ("a b", 1), ("ab", 3), ("ab-", 1)],
    ),
    (
        f"SELECT x, length(x) FROM {V} GROUP BY 1, 2 ORDER BY length(x), x {C} LIMIT 5",
        [("ab", 2), ("aB", 2), ("Ab", 2), ("-ab", 3), ("a-b", 3)],
    ),
    (
        f"SELECT lower(x), count(*) FROM {V} GROUP BY ROLLUP (lower(x))"
        f" ORDER BY lower(x) {C} LIMIT 4",
        [("-ab", 1), ("a-b", 1), ("a b", 1), ("ab", 3)],
    ),
    # IN over arrays.
    (f"SELECT ARRAY['ab-'] {C} IN (ARRAY['aB'], ARRAY['ab-'])", [(True,)]),
    (
        f"SELECT ARRAY['ab-'] {C} NOT IN (ARRAY['aB'], ARRAY['ab-']),"
        f" ARRAY['ab-'] {C} NOT IN (ARRAY['aB'], ARRAY['x']),"
        f" ARRAY['ab-'] {C} IN (ARRAY['aB'], NULL), ARRAY['ab-'] {C} IN (ARRAY['aB'])",
        [(False, True, None, False)],
    ),
    # An ordered-set aggregate's WITHIN GROUP.
    (f"SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY x {C}) FROM {V}", [("aB",)]),
    (
        f"SELECT percentile_disc(ARRAY[0, 0.25, 1]) WITHIN GROUP (ORDER BY x {C} DESC) FROM {V}",
        [(["its", "cote", "-ab"],)],
    ),
    (f"SELECT mode() WITHIN GROUP (ORDER BY x {C}) FROM {V}", [("-ab",)]),
    (
        f"SELECT length(x), percentile_disc(0.5) WITHIN GROUP (ORDER BY x {C}),"
        f" mode() WITHIN GROUP (ORDER BY x {C}) FROM {V} GROUP BY length(x) ORDER BY 1",
        [(2, "aB", "ab"), (3, "a b", "-ab"), (4, "cote", "ab--"), (5, "co-op", "co-op")],
    ),
    (
        f"SELECT rank('aB') WITHIN GROUP (ORDER BY x {C}),"
        f" dense_rank('aB') WITHIN GROUP (ORDER BY x {C}),"
        f" percent_rank('coop') WITHIN GROUP (ORDER BY x {C}),"
        f" cume_dist('ab-') WITHIN GROUP (ORDER BY x {C} DESC) FROM {V}",
        [(7, 7, 0.6428571428571429, 0.7333333333333333)],
    ),
    (f"SELECT rank(3, 'aB') WITHIN GROUP (ORDER BY length(x), x {C}) FROM {V}", [(8,)]),
]


@pytest.mark.backlog_fixed("RP-2116")
@pytest.mark.parametrize(("sql", "rows"), COMPARED_LAST, ids=range(len(COMPARED_LAST)))
def test_every_ordering_use_of_a_moved_libc_collation_compares_on_windows(
    tmp_path: Path, sql: str, rows: list
) -> None:
    """A grouped query's ORDER BY, `IN` over arrays and an ordered-set
    aggregate's `WITHIN GROUP` were each refused (0A000)."""
    only_on("win32", why=WHY)
    with _moved_store(tmp_path) as conn:
        assert pg_answer(conn, sql) == ("ok", rows)


@pytest.mark.backlog_fixed("RP-2116")
def test_a_partition_bound_under_a_moved_libc_collation_compares_on_windows(
    tmp_path: Path,
) -> None:
    """A range or list partition's bounds under the collation were refused
    (0A000): they are compared by `_wcscoll_l`, so `'Ab'` is above `'aB'`
    and `'co-op'` below `'coop'`, and a row is routed the same way."""
    only_on("win32", why=WHY)
    steps = [
        (f"CREATE TABLE q (x text {C}) PARTITION BY RANGE (x)", ("ok", "CREATE TABLE")),
        (
            "CREATE TABLE q_a PARTITION OF q FOR VALUES FROM (MINVALUE) TO ('aB')",
            ("ok", "CREATE TABLE"),
        ),
        (
            "CREATE TABLE q_c PARTITION OF q FOR VALUES FROM ('ab-') TO ('Ab')",
            ("err", "42P17", 'partition "q_c" would overlap partition "q_a"'),
        ),
        (
            "CREATE TABLE q_d PARTITION OF q FOR VALUES FROM ('Ab') TO ('aB')",
            ("err", "42P17", 'empty range bound specified for partition "q_d"'),
        ),
        (
            "CREATE TABLE q_b PARTITION OF q FOR VALUES FROM ('aB') TO ('coop')",
            ("ok", "CREATE TABLE"),
        ),
        (
            "CREATE TABLE q_e PARTITION OF q FOR VALUES FROM ('co-op') TO ('cz')",
            ("err", "42P17", 'partition "q_e" would overlap partition "q_b"'),
        ),
        (
            "CREATE TABLE q_f PARTITION OF q FOR VALUES FROM ('coop') TO (MAXVALUE)",
            ("ok", "CREATE TABLE"),
        ),
        (
            "INSERT INTO q VALUES ('ab-'), ('Ab'), ('ab'), ('aB'), ('co-op'), ('coop'),"
            " ('-ab'), ('its')",
            ("ok", "INSERT 0 8"),
        ),
        (
            "SELECT tableoid::regclass::text, x FROM q ORDER BY x",
            (
                "ok",
                [
                    ("q_a", "-ab"),
                    ("q_a", "ab"),
                    ("q_a", "ab-"),
                    ("q_b", "aB"),
                    ("q_b", "Ab"),
                    ("q_b", "co-op"),
                    ("q_f", "coop"),
                    ("q_f", "its"),
                ],
            ),
        ),
        (
            "INSERT INTO q_a VALUES ('coop')",
            ("err", "23514", 'new row for relation "q_a" violates partition constraint'),
        ),
        (
            "SELECT x, count(*) FROM q GROUP BY x ORDER BY x LIMIT 4",
            ("ok", [("-ab", 1), ("ab", 1), ("ab-", 1), ("aB", 1)]),
        ),
        (
            "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY x),"
            " mode() WITHIN GROUP (ORDER BY x), rank('aB') WITHIN GROUP (ORDER BY x) FROM q",
            ("ok", [("aB", "-ab", 4)]),
        ),
        (f"CREATE TABLE l (x text {C}) PARTITION BY LIST (x)", ("ok", "CREATE TABLE")),
        ("CREATE TABLE l_a PARTITION OF l FOR VALUES IN ('ab', 'aB')", ("ok", "CREATE TABLE")),
        (
            "CREATE TABLE l_b PARTITION OF l FOR VALUES IN ('Ab', 'ab')",
            ("err", "42P17", 'partition "l_b" would overlap partition "l_a"'),
        ),
        ("CREATE TABLE l_c PARTITION OF l FOR VALUES IN ('Ab', NULL)", ("ok", "CREATE TABLE")),
        ("INSERT INTO l VALUES ('ab'), ('Ab'), (NULL)", ("ok", "INSERT 0 3")),
        (
            "SELECT tableoid::regclass::text, x FROM l ORDER BY x",
            ("ok", [("l_a", "ab"), ("l_c", "Ab"), ("l_c", None)]),
        ),
    ]
    with _moved_store(tmp_path) as conn:
        got = [pg_answer(conn, sql) for sql, _ in steps]
    assert got == [want for _, want in steps]


#: PostgreSQL 15.20 (Windows, 2026-12-24); the same on every platform. Found
#: while closing RP-2116 and fixed with it.
ON_EVERY_PLATFORM = [
    # An ordered-set aggregate under a collation answers from its argument:
    # `percentile_disc` and `mode` returned the collation's sort key, and a
    # hypothetical row compared its text with the keys.
    (
        'SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY x COLLATE "und-x-icu"),'
        ' mode() WITHIN GROUP (ORDER BY x COLLATE "und-x-icu"),'
        " rank('aB') WITHIN GROUP (ORDER BY x COLLATE \"und-x-icu\"),"
        " cume_dist('ab-') WITHIN GROUP (ORDER BY x COLLATE \"und-x-icu\")"
        f" FROM {V}",
        ("ok", [("ab-", "-ab", 5, 0.5333333333333333)]),
    ),
    # A number or a boolean under COLLATE is no output position (it sorted
    # by nothing and answered).
    (
        f'SELECT x FROM {V} ORDER BY 1 COLLATE "C"',
        ("err", "42804", "collations are not supported by type integer"),
    ),
    (
        f'SELECT x FROM {V} ORDER BY 2.5 COLLATE "C"',
        ("err", "42804", "collations are not supported by type numeric"),
    ),
    (
        f'SELECT x FROM {V} ORDER BY 99999999999 COLLATE "C"',
        ("err", "42804", "collations are not supported by type bigint"),
    ),
    (
        f'SELECT x FROM {V} ORDER BY true COLLATE "C"',
        ("err", "42804", "collations are not supported by type boolean"),
    ),
    # A window over a grouped query: an ORDER BY naming an output column
    # (42703 `column "n" does not exist`), a GROUP BY position that is not
    # the first target, and a grouped expression (42803).
    (
        f"SELECT length(x) AS n, max(x), row_number() OVER (ORDER BY length(x) DESC) FROM {V}"
        " GROUP BY length(x) ORDER BY n",
        ("ok", [(2, "ab", 4), (3, "its", 3), (4, "it's", 2), (5, "co-op", 1)]),
    ),
    (
        f"SELECT count(*), length(x), sum(count(*)) OVER (ORDER BY length(x))::int FROM {V}"
        " GROUP BY 2 ORDER BY 2",
        ("ok", [(3, 2, 3), (5, 3, 8), (5, 4, 13), (1, 5, 14)]),
    ),
    (
        "SELECT lower(x), count(*), rank() OVER (ORDER BY count(*) DESC, lower(x) COLLATE \"C\")"
        f" FROM {V} GROUP BY lower(x) ORDER BY 3, 1 LIMIT 4",
        ("ok", [("ab", 3, 1), ("-ab", 1, 2), ("a b", 1, 3), ("a-b", 1, 4)]),
    ),
]


@pytest.mark.backlog_fixed("RP-2116")
@pytest.mark.parametrize(("sql", "want"), ON_EVERY_PLATFORM, ids=range(len(ON_EVERY_PLATFORM)))
def test_what_closing_rp_2116_found_on_every_platform(pg: Any, sql: str, want: tuple) -> None:
    assert pg_answer(pg, sql) == want
