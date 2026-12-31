"""Gap tests for how long the Rust PG server takes over catalog queries real
clients send (`tasks/backlog-rust-postgres.md`, "Found by the corpus test").

Found on 2026-10-21, when `tests/test_rust_pg_corpora.py` first ran every
corpus: `psql_describe` took 268 s, 263 of them in four runs of the column
query psql sends for `\\d <table>`.

Timed with `time.perf_counter()`: before Python 3.13, `time.monotonic()` on
Windows ticks every 15.6 ms, so a query of a few milliseconds measured 0 or
15.6 ms and a ratio of two of them was the clock's, not the server's.
"""

from __future__ import annotations

import statistics
import time
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest

#: psql 15's column query for `\d`, cut to the correlated subquery that holds
#: all the time: a comma join of pg_collation and pg_type, filtered by
#: equalities on the OUTER row's columns.
COLLATION_QUERY = (
    "SELECT a.attname, (SELECT c.collname FROM pg_catalog.pg_collation c, "
    "pg_catalog.pg_type t WHERE c.oid = a.attcollation AND t.oid = a.atttypid "
    "AND a.attcollation <> t.typcollation) FROM pg_catalog.pg_attribute a "
    "WHERE a.attrelid = 'rp_cx'::pg_catalog.regclass AND a.attnum > 0 "
    "AND NOT a.attisdropped ORDER BY a.attnum"
)

#: PostgreSQL 15.19 answered in 3.5 ms. A debug `secantusd-pg` took 64 s,
#: for one column as for three. The query is timed WARM, on its second run:
#: the first query after any DDL rebuilt the whole of `pg_attribute` (RP-715),
#: which cost a debug build 0.6 s on a fast laptop and took a slow CI runner
#: past this budget on 2026-11-09 (PR #2552); it still grows with the
#: schema. Warm, a debug build answers in about 0.007 s, so the budget is
#: far from both answers.
BUDGET_SECONDS = 2.0


@pytest.mark.backlog_fixed("RP-077")
def test_psql_describe_collation_subquery(pg: Any) -> None:
    """PostgreSQL 15.19 answers `[('v', 'C')]` (measured on a private
    cluster: the scenario creates a table) in milliseconds, because the
    subquery's equalities on the outer row pick one pg_collation row and one
    pg_type row. Evaluating the 911 x 181 cross product is the same answer,
    a minute later.

    The first run after the `CREATE TABLE` is not timed: it pays for
    rebuilding the catalog after DDL (RP-715). Only decoded catalog rows and
    plans are cached, never a result, so the second run still evaluates the
    subquery for every column."""
    pg.execute('CREATE TABLE rp_cx (v text COLLATE "C")')
    assert pg.execute(COLLATION_QUERY).fetchall() == [("v", "C")]
    start = time.perf_counter()
    rows = pg.execute(COLLATION_QUERY).fetchall()
    elapsed = time.perf_counter() - start
    assert rows == [("v", "C")]
    assert elapsed < BUDGET_SECONDS, f"{elapsed:.1f} s for one column"


def _first_and_warm(pg: Any, prefix: str, rounds: int = 3) -> tuple[float, float]:
    """The fastest of `rounds` first runs of the collation query, each
    straight after a `CREATE TABLE`, and the fastest of the warm runs after
    them."""
    firsts, warms = [], []
    for i in range(rounds):
        pg.execute(f'CREATE TABLE {prefix}_{i} (v text COLLATE "C")')
        query = COLLATION_QUERY.replace("'rp_cx'", f"'{prefix}_{i}'")
        start = time.perf_counter()
        assert pg.execute(query).fetchall() == [("v", "C")]
        firsts.append(time.perf_counter() - start)
        for _ in range(2):
            start = time.perf_counter()
            pg.execute(query).fetchall()
            warms.append(time.perf_counter() - start)
    return min(firsts), min(warms)


@pytest.mark.backlog_fixed("RP-715")
def test_the_first_catalog_query_after_ddl_costs_what_the_next_does(pg: Any) -> None:
    """PostgreSQL 15.19 (private cluster, 2026-11-09) answers the collation
    query in 0.9 ms straight after a `CREATE TABLE` and 0.2 ms after that:
    DDL invalidates only the cache entries it changed (`inval.c`). A debug
    `secantusd-pg` took 0.58 s and then 0.016 s, because any DDL rebuilt
    `pg_attribute` whole, PostgreSQL's own 3,054 rows with it, and built it
    twice (the query, and the walk that counts its catalog reads). Since
    those rows are built once per process, a debug build takes about 0.02 s
    and then 0.007 s (2026-11-12).

    A ratio, not a budget, so the verdict holds on any runner and any build:
    the fastest first-after-DDL run of three against the fastest warm run."""
    first, warm = _first_and_warm(pg, "rp715")
    assert first < 3 * warm + 0.02, (
        f"first query after DDL {first * 1000:.0f} ms, warm {warm * 1000:.0f} ms"
    )


#: User tables added between the two measurements.
GROWTH_TABLES = 400


@pytest.fixture
def pg_pair(tmp_path: Path) -> Iterator[tuple[Any, Any]]:
    """Connections to two `secantusd-pg`s of the test's own: one schema
    stays empty while the test grows the other."""
    from tests.test_rust_pgserver_slice import _Server

    (tmp_path / "small").mkdir()
    (tmp_path / "large").mkdir()
    with (
        _Server(tmp_path / "small") as small_server,
        _Server(tmp_path / "large") as large_server,
        small_server.connect() as small,
        large_server.connect() as large,
    ):
        yield small, large


#: Rounds each paired timing takes.
ROUNDS = 15

#: Runs on each server a round takes the fastest of.
TRIALS = 3


def _paired(
    small: Any, large: Any, run: Callable[[Any, str], float], prefix: str
) -> list[tuple[float, float]]:
    """`ROUNDS` timings of `run` on each connection, taken in pairs back to
    back so the machine's load meets both alike: a minimum taken over each
    server's runs apart let a load that rose or fell between them flip the
    verdict either way (2026-11-13; CI on 2026-11-14, -15 and -17).

    Each round is the fastest of `TRIALS` runs on each server, the two
    servers' runs interleaved and the one that goes first alternating from
    round to round, after a round on each that is not counted. One run a
    pair was not enough on CI (2026-11-18, snapshot PR #2874): the rounds'
    ratios fell in two clusters, about 0.95 and 1.2, as a stall of a few
    milliseconds (a runner shared with three other test workers) landed on
    one server's run or the other's, and the median took whichever cluster
    held eight of the fifteen. A stall only adds time, so the fastest of
    runs taken milliseconds apart is the run without one, and it meets the
    same load as its pair's. The first round, which also pays for the
    connection's first catalog reads (134 ms against 28 on that run), and a
    fixed order, which always gave one server the run straight after the
    other's, are kept out of the verdict too."""
    run(small, f"{prefix}_s_w")
    run(large, f"{prefix}_l_w")
    pairs = []
    for i in range(ROUNDS):
        best = [float("inf"), float("inf")]
        for t in range(TRIALS):
            order = ((0, small), (1, large)) if (i + t) % 2 == 0 else ((1, large), (0, small))
            for side, conn in order:
                best[side] = min(best[side], run(conn, f"{prefix}_{'sl'[side]}_{i}_{t}"))
        pairs.append((best[0], best[1]))
    return pairs


def _median_excess(pairs: list[tuple[float, float]], factor: float) -> float:
    """The median over the rounds of how far the large server's run went
    past `factor` times its pair's: one noisy round, on either side, cannot
    move it."""
    return statistics.median(large - factor * small for small, large in pairs)


def _describe(pairs: list[tuple[float, float]], what: str, tables: int) -> str:
    small = statistics.median(s for s, _ in pairs)
    large = statistics.median(big for _, big in pairs)
    return (
        f"{what}: median {small * 1000:.1f} ms with no other table, "
        f"{large * 1000:.1f} ms with {tables}"
    )


def _ratios(pairs: list[tuple[float, float]], what: str, tables: int) -> str:
    """Each round's large-over-small ratio and the median, for the log of a
    run that passes as well as one that fails."""
    ratios = sorted(large / small for small, large in pairs)
    return (
        f"{_describe(pairs, what, tables)}; ratio median "
        f"{statistics.median(ratios):.2f}, rounds {' '.join(f'{r:.2f}' for r in ratios)}"
    )


def _first_collation(conn: Any, table: str) -> float:
    """The collation query's first run straight after a `CREATE TABLE`."""
    conn.execute(f'CREATE TABLE {table} (v text COLLATE "C")')
    query = COLLATION_QUERY.replace("'rp_cx'", f"'{table}'")
    start = time.perf_counter()
    assert conn.execute(query).fetchall() == [("v", "C")]
    return time.perf_counter() - start


def _grow(conn: Any, prefix: str, tables: int) -> None:
    for i in range(tables):
        conn.execute(f"CREATE TABLE {prefix}_grow_{i} (a int, b text)")


@pytest.mark.backlog_fixed("RP-715")
def test_the_first_catalog_query_after_ddl_does_not_grow_with_the_schema(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.19 answers the first collation query after a `CREATE
    TABLE` in the same time however many other tables there are (0.33 ms
    with 200, 0.20 ms with 400, private cluster, 2026-11-12): its scans read
    the one relation's rows by index, and DDL invalidates only the cache
    entries it changed (`inval.c`). A debug `secantusd-pg` took about
    0.010 s with no other table, 0.049 s with 400 and 0.092 s with 800
    (2026-11-12): a read of one type's `pg_type` row built every type's row,
    the catalog-read walk counted every `pg_attribute` row for a sequential
    scan PostgreSQL does not make (RP-909), and each catalog version
    re-decoded every table definition, read each table's index list and
    copied the definitions several times over. Since then a debug build
    takes about 0.011 s with none and 0.023 s with 400.

    A server with 400 more tables against one with none, within twice
    plus 10 ms.

    Measured as 15 paired rounds (`_paired`), the median of the large
    server's run less twice times its pair's under 10 ms (2026-11-17: the
    minima of each server's runs taken apart let CI's noise flip verdicts,
    PRs #2732, #2744, #2769 and #2794)."""
    small, large = pg_pair
    _grow(large, "rp715", GROWTH_TABLES)
    pairs = _paired(small, large, _first_collation, "rp715a")
    assert _median_excess(pairs, 2) < 0.01, _describe(pairs, "first query after DDL", GROWTH_TABLES)


@pytest.mark.backlog_fixed("RP-911")
def test_the_first_catalog_query_after_ddl_costs_the_same_at_800_tables(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.19 answers the first collation query after a `CREATE
    TABLE` in the same time however many other tables there are (0.33 ms
    with 200, 0.20 ms with 400, private cluster, 2026-11-12). A debug
    `secantusd-pg` took about 0.011 s with no other table and 0.036 s with
    800, and after three passes over the republication (2026-11-12 and
    -13) about 0.010 s and 0.018 s. Since the planner derives the row
    types, the plain tables' `tableoid` and the publishable relations from
    the documents they were published with only when a statement looks one
    up, a `pg_catalog` type's name is answered without them, and a keyed
    `pg_attribute` read decodes its own relation's composite alone, about
    0.010 s and 0.014 s (2026-11-13).

    The first-after-DDL run on a server with 800 more tables against one
    with none, within
    twice plus 2 ms: the growth this guards against was more than three
    times (0.011 s against 0.036 s), and what is left of it is the next
    test's. Half again plus 2 ms failed CI on 2026-11-14 at 24 ms and
    39 ms (PR #2732, a ratio of 1.62) and passed the same commits on a
    rerun: CI's ratio moves between about 1.4 and 1.6 from run to run, so
    a bound at 1.5 measured the runner's noise. The bound was half again
    plus 5 ms until 2026-11-13, when the gap shrank to about 12 ms and 5 ms fell inside the runs'
    noise. A quarter again plus 2 ms, tried the same day, passed a debug
    build here (10.1 ms and 13.7 ms) only through its 2 ms, and failed CI,
    whose runs are about three times slower (29 ms and 41 ms, PR #2716):
    the ratio is about 1.4 on both, so the absolute term is kept small.
    Until the same day the two were measured one after the other on one
    server, and a machine loaded by another build failed it twice in six.

    Measured as 15 paired rounds (`_paired`), the median of the large
    server's run less twice times its pair's under 2 ms (2026-11-17: the
    minima of each server's runs taken apart let CI's noise flip verdicts,
    PRs #2732, #2744, #2769 and #2794)."""
    small, large = pg_pair
    _grow(large, "rp911", 2 * GROWTH_TABLES)
    pairs = _paired(small, large, _first_collation, "rp911a")
    assert _median_excess(pairs, 2) < 0.002, _describe(
        pairs, "first query after DDL", 2 * GROWTH_TABLES
    )


@pytest.mark.backlog_fixed("RP-911")
def test_the_first_catalog_query_after_ddl_costs_the_same_at_800_tables_within_a_tenth(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.19 answers the first collation query after a `CREATE
    TABLE` in the same time however many other tables there are (0.33 ms
    with 200, 0.20 ms with 400, private cluster, 2026-11-12): DDL
    invalidates only the cache entries of the rows it changed (`inval.c`),
    and its scans read one relation's rows by index.

    A debug `secantusd-pg` on arm64 macOS took a median ratio of 1.2 to
    1.27 at 800 tables until 2026-11-18 (12-14 ms against 15-17 ms): the
    query's `'t'::regclass` listed every relation to find one name, and
    the keyed `pg_attribute` read built a map of every relation's oid,
    scanned every composite for its key and filled its rows from a map of
    every table. Each now looks up the one relation: `regclass` asks the
    catalog by name, and the relation and type oids are found through an
    index kept current from the documents a commit changed. Ratios of 1.04
    to 1.14 followed, six of six runs at a load average near 11.

    The first-after-DDL run on a server with 800 more tables against one
    with none, within a tenth again plus 1 ms, measured as 15 paired
    rounds (`_paired`): the median of the large server's run less 1.1
    times its pair's under 1 ms (2026-11-17: the minima of each server's
    runs taken apart let CI's noise flip verdicts, PRs #2732, #2744, #2769
    and #2794)."""
    small, large = pg_pair
    _grow(large, "rp911", 2 * GROWTH_TABLES)
    pairs = _paired(small, large, _first_collation, "rp911c")
    print(_ratios(pairs, "first query after DDL", 2 * GROWTH_TABLES))
    assert _median_excess(pairs, 1.1) < 0.001, _describe(
        pairs, "first query after DDL", 2 * GROWTH_TABLES
    )


@pytest.mark.backlog_fixed("RP-1073")
def test_the_first_catalog_query_after_ddl_costs_the_same_at_3200_tables_within_a_tenth(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.19 answers the first collation query after a `CREATE
    TABLE` in the same time however many other tables there are (0.33 ms
    with 200, 0.20 ms with 400, private cluster, 2026-11-12).

    A debug `secantusd-pg` on arm64 macOS, one server grown in steps
    (2026-11-19): a median of 11.5 ms with no other table, 11.8 ms with
    800, 13.5 ms with 2,400 and 15.9 ms with 4,800, about 0.9 ms more for
    each thousand tables; paired here, 13.7 ms against 16.4 ms at 3,200
    (a ratio of 1.20, 2026-11-25). Each catalog version republished the
    planner's tables by walking every definition: a set of every table's
    name copied out of them (`set_relation_keys`), which a miss then
    searched, and the partitions, the inheriting, temporary and collating
    tables, and a keyed `pg_attribute` read's own tables, each found by a
    walk of its own. The definitions are now installed as shared, found
    by name with a binary search, and those few tables are kept with the
    committed version and patched from what a commit changed, as
    PostgreSQL rebuilds only the cache entries an invalidation names. Then
    13.1 ms against 14.3 ms (1.10, 2026-11-25), at the bound; CI's
    runner measured 1.22 and 1.14 on two snapshots in a row, then passed.
    Most of what was left came from mongod's storage model: a full read
    of the table catalog returns its documents in RecordId order, so on
    any schema whose names were not created in sorted order the version
    had no sorted `_id`s, the patch of the definitions a commit changed
    (RP-911) and the binary search by name never ran, and each version
    re-read every definition and built a set of every name. The version
    now keeps a sorted index of the names beside the definitions, patched
    from what a commit changed, and the partitioned, partition and temp
    tables, `cr_relation_in`'s table and the composite index by oid are
    found through it or patched the same way. Then 14.1 ms against
    14.4 ms (a ratio median of 1.02, rounds 1.01 to 1.04, 2026-11-26).

    The same bound as at 800 tables, a tenth again plus 1 ms, with four
    times as many tables."""
    small, large = pg_pair
    _grow(large, "rp_g32", 8 * GROWTH_TABLES)
    pairs = _paired(small, large, _first_collation, "rp_g32")
    print(_ratios(pairs, "first query after DDL", 8 * GROWTH_TABLES))
    assert _median_excess(pairs, 1.1) < 0.001, _ratios(
        pairs, "first query after DDL", 8 * GROWTH_TABLES
    )


def _create(conn: Any, table: str) -> float:
    """One `CREATE TABLE`."""
    start = time.perf_counter()
    conn.execute(f'CREATE TABLE {table} (v text COLLATE "C")')
    return time.perf_counter() - start


@pytest.mark.backlog_fixed("RP-921")
def test_create_table_costs_the_same_at_400_tables(pg_pair: tuple[Any, Any]) -> None:
    """PostgreSQL 15.19 runs a `CREATE TABLE` in the same time however many
    other tables there are (0.41 ms with none, 0.37 ms with 800, private
    cluster, 2026-11-13). A debug `secantusd-pg` took about 1.4 ms with
    none and 42 ms with 800 (2026-11-13): after the table was made, its new
    indexes' page models were looked for (`btree_built`: the hash, other
    access-method and B-tree shapes), and each look listed every table's
    index relations from the whole catalog, read and decoded afresh while
    the statement ran; its check that no index already had the name
    decoded the whole catalog too. With both reading only what they need,
    1.2 ms and 5.9 ms (RP-928 holds the rest).

    A server with 400 more tables against one with none, within
    four times plus 5 ms: the growth this guards
    against was about thirty times. Half again plus 5 ms failed CI on
    2026-11-14 at 2.6 ms and 9.7 ms (PR #2744) and passed the same commits
    on a rerun: CI runs about three times slower than a laptop, so the
    residual growth RP-928 holds already fills most of a fixed 5 ms
    there.

    Measured as 15 paired rounds (`_paired`), the median of the large
    server's run less four times its pair's under 5 ms (2026-11-17: the
    minima of each server's runs taken apart let CI's noise flip verdicts,
    PRs #2732, #2744, #2769 and #2794)."""
    small, large = pg_pair
    _grow(large, "rp_ct", GROWTH_TABLES)
    pairs = _paired(small, large, _create, "rp_ct")
    assert _median_excess(pairs, 4) < 0.005, _describe(pairs, "CREATE TABLE", GROWTH_TABLES)


def _first_over_columns(columns: str) -> Callable[[Any, str], float]:
    """The collation query's first run straight after a `CREATE TABLE` of
    two columns `a` and `b` of `columns`, neither with a collation."""

    def run(conn: Any, table: str) -> float:
        conn.execute(f"CREATE TABLE {table} ({columns})")
        query = COLLATION_QUERY.replace("'rp_cx'", f"'{table}'")
        start = time.perf_counter()
        assert conn.execute(query).fetchall() == [("a", None), ("b", None)]
        return time.perf_counter() - start

    return run


@pytest.mark.backlog_fixed("RP-927")
def test_the_first_catalog_query_after_ddl_over_two_column_types_costs_the_same_at_400_tables(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.19 answers the collation query for a table of an `int`
    and a `text` column, straight after its `CREATE TABLE`, in the same time
    however many other tables there are (0.35 ms with none, 0.33 ms with
    800, private cluster, 2026-11-13): the subquery reads one `pg_type` row
    per column through the type oid's index. Before RP-927 a debug `secantusd-pg` took
    about 0.016 s with none and 0.10 s with 800 (2026-11-13): one keyed
    build per catalog per message cycle, so the second column's type, a
    second key in the cycle, builds every `pg_type` row, each table's row
    type with its owner from all of `pg_class`.

    The fastest of five with 400 more tables against the fastest with none,
    within half again plus 5 ms.

    Measured as 15 paired rounds (`_paired`), the median of the large
    server's run less 1.5 times its pair's under 5 ms (2026-11-17: the
    minima of each server's runs taken apart let CI's noise flip verdicts,
    PRs #2732, #2744, #2769 and #2794)."""
    small, large = pg_pair
    _grow(large, "rp_tt", GROWTH_TABLES)
    pairs = _paired(small, large, _first_over_columns("a int, b text"), "rp_tt")
    assert _median_excess(pairs, 1.5) < 0.005, _describe(
        pairs, "first query after DDL", GROWTH_TABLES
    )


@pytest.mark.backlog_fixed("RP-928")
def test_create_table_costs_the_same_at_800_tables_within_a_tenth(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.19 runs a `CREATE TABLE` in the same time however many
    other tables there are (0.41 ms with none, 0.37 ms with 800, private
    cluster, 2026-11-13): it finds a clashing relation by name through
    `pg_class`'s name index (`get_relname_relid`). Once its index builds
    stopped reading every table (RP-921), a debug `secantusd-pg` took about
    1.2 ms with none and 5.9 ms with 800 (2026-11-13): its checks that the
    name is free list every composite type and every table's indexes.
    Those became lookups by name (2026-11-14), and the last pass over every
    relation, the hash-index check's map of every relation's oid rebuilt
    after the statement's own catalog write, became a lookup of the one
    relation's key (2026-11-15: 2.9 ms to 1.6 ms with 800, nineteen of
    twenty runs alone within the bound at a load average near 13).

    A server with 800 more tables against one with none, within
    twice plus 2 ms. As the gap test it held a tenth
    again plus 1 ms, which measured the growth then left (about 5x); kept as
    the regression bound once RP-928 closed, it failed CI on 2026-11-15 at
    1.8 ms and 3.2 ms (rm snapshot PR #2769, a shared-storage change that
    does not scale with tables): a millisecond under CI load is noise.
    Twice plus 2 ms still catches a return of that growth.

    Measured as 15 paired rounds (`_paired`), the median of the large
    server's run less twice times its pair's under 2 ms (2026-11-17: the
    minima of each server's runs taken apart let CI's noise flip verdicts,
    PRs #2732, #2744, #2769 and #2794)."""
    small, large = pg_pair
    _grow(large, "rp_ct8", 2 * GROWTH_TABLES)
    pairs = _paired(small, large, _create, "rp_ct8")
    assert _median_excess(pairs, 2) < 0.002, _describe(pairs, "CREATE TABLE", 2 * GROWTH_TABLES)


@pytest.mark.backlog_fixed("RP-970")
def test_the_first_catalog_query_after_ddl_over_two_user_types_costs_the_same_at_400_tables(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.19 answers the collation query for a table of two
    columns of two user enums, straight after its `CREATE TABLE`, in the
    same time however many other tables there are (0.15 ms with none, 0.22
    ms with 400, private cluster, 2026-11-14): one `pg_type` row per column
    through the oid index. A debug `secantusd-pg` took 22 ms with none and
    79 ms with 400 (2026-11-14): a key of a user type built every user
    type, and the second one in a message cycle built every row. Since
    RP-970 a user type's key builds that type's row alone.

    The bound is RP-927's: a server with 400 more tables against one with
    none, within half again plus 5 ms.

    Measured as 15 paired rounds (`_paired`), the median of the large
    server's run less 1.5 times its pair's under 5 ms (2026-11-17: the
    minima of each server's runs taken apart let CI's noise flip verdicts,
    PRs #2732, #2744, #2769 and #2794)."""
    small, large = pg_pair
    for conn in pg_pair:
        conn.execute("CREATE TYPE rp_e1 AS ENUM ('x')")
        conn.execute("CREATE TYPE rp_e2 AS ENUM ('y')")
    _grow(large, "rp_te", GROWTH_TABLES)
    pairs = _paired(small, large, _first_over_columns("a rp_e1, b rp_e2"), "rp_te")
    assert _median_excess(pairs, 1.5) < 0.005, _describe(
        pairs, "first query after DDL", GROWTH_TABLES
    )


BLOCK_STATEMENTS = 16
BLOCK_SAMPLE = 4

#: Blocks each server runs for RP-1765's comparison, each position taking
#: the fastest. Three let a stretch of unfair scheduling that met all of
#: one side's blocks decide it: once in ten under three CPU hogs on main
#: and on a fixed build alike, with 0.2 to 0.5 ms of real growth
#: (2026-12-03, diagnostic runs 47089838700 and 47089825099; main's
#: backlog-long lane, run 47085345697, 7.3 against 8.3 ms). Five still let
#: one in a few decide it: PR #3525's run 47267858418 (6.8 against 7.9 ms)
#: and #3556's run 47429921277 (6.8 against 8.0 ms), where each statement
#: waits on about fourteen of WiredTiger's own syncs (RP-1876) and the real
#: growth profiled on that runner is about 0.1 ms. Fifteen: twenty runs on
#: CI's runner each within 0.02 to 0.23 ms (diagnostic run 47434334157,
#: 2026-12-04), the bound unchanged, so growth like the 3 ms before #3494
#: still fails every time.
BLOCK_ROUNDS = 15


def _block_costs(conn: Any, prefix: str) -> list[float]:
    """The time each of `BLOCK_STATEMENTS` `CREATE TABLE`s takes inside one
    `BEGIN` ... `COMMIT`, in order. The `COMMIT` is not timed, so the
    runner's fsync cost is in none of them."""
    costs = []
    with conn.transaction():
        for i in range(BLOCK_STATEMENTS):
            start = time.perf_counter()
            conn.execute(f"CREATE TABLE {prefix}_{i} (a int, b text)")
            costs.append(time.perf_counter() - start)
    return costs


@pytest.mark.backlog_fixed("RP-1112")
def test_ten_create_tables_in_one_block_cost_what_they_do_one_at_a_time(pg: Any) -> None:
    """A migration tool (Alembic, Django) runs its DDL inside one
    transaction block. PostgreSQL 15.20 takes the same time for ten
    `CREATE TABLE`s inside one `BEGIN` ... `COMMIT` as for ten in
    autocommit (private cluster, 2026-11-26: 317 ms against 266 ms for
    ten, 82 ms against 62 ms for twenty, with fsync): a statement in the
    block reads its own transaction's catalog rows through the same
    caches and indexes, so the last statement in a block costs what the
    first does. A debug `secantusd-pg` on arm64 macOS took 4.3 s for ten
    in a block against 0.7 s in autocommit, and 14.2 s against 1.2 s for
    twenty (2026-11-26): each DDL in the block cost more than the one
    before it, so a block's cost grew with the square of its statements.

    The cause was the oid counter. Each `CREATE TABLE` mints its oids
    outside the block, as PostgreSQL's `GetNewObjectId` reads shared
    memory, and those commits counted as ones the next statement might
    read: under READ COMMITTED it was moved onto a new snapshot, which
    replays every write the block has made, the WiredTiger creates of
    its tables among them. The staleness check now passes over the
    counter as it does a sequence the block did not write. Then 24 to
    67 ms a statement, flat over thirty, and twenty in one simple query
    0.73 s (2026-11-28).

    First written as ten in a block against ten in autocommit, within
    twice plus 50 ms. That compared the block with the runner's commit
    cost: CI's Linux runner commits far faster than macOS's `dsync`
    (62 ms for ten in autocommit), and the ratio passed once there
    (run 45774818452, PR #3019, 2026-11-26) while failing at 224 ms
    against 62 ms on the next. So it now compares the block with itself:
    the median of the last four of sixteen statements within twice the
    median of the first four plus 2 ms, each position the fastest of two
    blocks, which no commit cost enters."""
    rounds = [_block_costs(pg, f"rp_blk{t}") for t in range(2)]
    costs = [min(r[i] for r in rounds) for i in range(BLOCK_STATEMENTS)]
    early = statistics.median(costs[:BLOCK_SAMPLE])
    late = statistics.median(costs[-BLOCK_SAMPLE:])
    assert late < 2 * early + 0.002, (
        f"{BLOCK_STATEMENTS} CREATE TABLEs in one block: the first {BLOCK_SAMPLE} "
        f"{early * 1000:.1f} ms each, the last {BLOCK_SAMPLE} {late * 1000:.1f} ms each "
        f"(all: {', '.join(f'{c * 1000:.0f}' for c in costs)} ms)"
    )


@pytest.mark.backlog_fixed("RP-1765")
def test_a_create_table_in_a_block_costs_the_same_at_1600_tables(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.20 takes the same time for a `CREATE TABLE` inside a
    transaction block whatever the schema holds (private cluster,
    2026-12-02: the second to eighth of eight in a block 3.0 ms each with
    no other table, 3.2 ms with 400). A debug `secantusd-pg` on Linux
    (Ubuntu 24.04 / WSL2, `8db35e7a8`) took 41.4 ms with none and 141.6 ms
    with 400, where autocommit stayed at 35 ms: every statement after
    the block's first DDL rebuilds the catalog the planner sees from all
    of the schema. Same block on both servers, taken in alternation,
    each position the fastest of its rounds: the last four of sixteen
    on the grown server within a twentieth again of the empty one's,
    plus 0.5 ms -- a bound PostgreSQL's own 3.0 / 3.2 ms meets.

    Partly fixed (PR #3462): a block's reads of what it did not write
    come from the shared caches, and its own through its transaction,
    as PostgreSQL's relation cache serves a relation the transaction has
    not invalidated. A debug build on WSL2 then measured 32.8 ms with no
    other table and 35.8 ms with 400 (passing), but Linux CI's
    backlog-long lane still measured 10.1 ms against 13.6 ms. The old
    bound (a tenth again plus 2 ms, 13.1 ms there) then sat at the
    measurement and decided by chance: main's backlog lane passed it
    (run 46916864555) where backlog-long failed it. The tighter bound
    (11.1 ms there) is what PostgreSQL meets, and what the open item
    misses by 2.5 ms.

    Fixed (PR #3494), profiled on CI's runner: placing each new table
    listed every row type to find its own, a transaction's end read every
    catalog page with an unsettled deleter, and each statement of a block
    walked every definition for the special tables, re-keyed the whole
    type catalog to lay the block's own rows over it, and listed every
    relation. Ten runs on CI's runner then measured 7.2 to 7.6 ms with no
    other table against 7.3 to 7.9 ms with 400, all within the bound
    (before: 7.1 to 7.8 against 9.8 to 11.8, none).

    At 400 tables the bound left under 1 ms for the noise of the dozen
    syncs a statement waits on, and noise still decided it (main's run
    52991619924, 5.5 against 6.4 ms, 2026-12-31) where the server's CPU
    time a statement did not grow: 13.2 ms with none, 14.8 with 400, 13.7
    with 1,600, 14.1 with 4,800 (arm64 macOS). So it is asked at 1,600
    tables with the same growth allowed for each: real growth is four
    times as large there and the noise is not. Ten runs each on CI's
    runner (run 53003789524): 0.1 to 0.5 ms more than with none, of the 3
    ms allowed, and before #3494 5.1 to 5.7 ms more, of 3.7 allowed."""
    small, large = pg_pair
    _grow(large, "rp_bg", 4 * GROWTH_TABLES)
    rounds: dict[int, list[list[float]]] = {0: [], 1: []}
    for r in range(BLOCK_ROUNDS):
        for side, conn in ((0, small), (1, large)) if r % 2 == 0 else ((1, large), (0, small)):
            rounds[side].append(_block_costs(conn, f"rp_bg{side}_{r}"))
    best = {
        side: [min(b[i] for b in blocks) for i in range(BLOCK_STATEMENTS)]
        for side, blocks in rounds.items()
    }
    late = {side: statistics.median(c[-BLOCK_SAMPLE:]) for side, c in best.items()}
    assert late[1] - late[0] < 4 * (0.05 * late[0] + 0.0005), (
        f"the last {BLOCK_SAMPLE} of {BLOCK_STATEMENTS} CREATE TABLEs in a block: "
        f"{late[0] * 1000:.1f} ms each with no other table, "
        f"{late[1] * 1000:.1f} ms with {4 * GROWTH_TABLES}"
    )


#: A join of `pg_attribute` to `pg_class` by a relation's name, as `psql`'s
#: `\d` family and ORM introspection write it.
JOIN_BY_NAME_QUERY = (
    "SELECT a.attname, coll.collname FROM pg_catalog.pg_attribute a "
    "JOIN pg_catalog.pg_class c ON c.oid = a.attrelid "
    "LEFT JOIN pg_catalog.pg_collation coll ON coll.oid = a.attcollation "
    "WHERE c.relname = 'rp_jn' AND a.attnum > 0"
)


def _join_by_name(conn: Any, _: str) -> float:
    start = time.perf_counter()
    assert conn.execute(JOIN_BY_NAME_QUERY).fetchall() == [("v", "C")]
    return time.perf_counter() - start


@pytest.mark.backlog_fixed("RP-1768")
def test_a_catalog_join_by_relation_name_costs_the_same_at_400_tables(
    pg_pair: tuple[Any, Any],
) -> None:
    """PostgreSQL 15.20 answers a join of `pg_attribute` to `pg_class` by
    a relation's name through `pg_class_relname_nsp_index` and
    `pg_attribute_relid_attnum_index`, in the same time whatever the
    schema holds (throwaway private cluster, 2026-12-02: 0.3 ms with no
    other table, 0.4 ms with 3,200). A release `secantusd-pg` on Linux
    (`8db35e7a8`) took 21.9 ms and 483.9 ms, a debug one 5.7 s at 3,733
    relations: the join reads every relation's attributes. Paired rounds
    as the other pairs here; within a tenth again plus 1 ms with 400
    tables. Fixed 2026-12-02: the catalog is read for the other side's
    key, `pg_class` by name builds that name's rows, a prepared Execute
    reads the shared definitions, and the page model's inner index scan
    is keyed per outer row: five runs of five passed on Linux (debug
    build, medians 19.4 to 20.6 ms with no other table)."""
    small, large = pg_pair
    for conn in (small, large):
        conn.execute('CREATE TABLE rp_jn (v text COLLATE "C")')
    _grow(large, "rp_jg", GROWTH_TABLES)
    pairs = _paired(small, large, _join_by_name, "rp_jn")
    assert _median_excess(pairs, 1.1) < 0.001, _ratios(pairs, "catalog join by name", GROWTH_TABLES)
