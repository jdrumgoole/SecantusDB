"""Gap tests of RP-1227: a join holds every joined row in memory before the
aggregate (or the client) sees the first.

PostgreSQL 15.20 (a private cluster) runs `select count(*) from e join f
on e.a > f.a` over `e` (2,000 rows) and `f` (100) as an Aggregate over a
Nested Loop with a Join Filter, `f` under a Materialize: it holds the 100
inner rows and none of the 194,950 joined ones, and answers in 15 ms. Every
aggregate below is the same plan with a different Aggregate on top (a
HashAggregate for the GROUP BY), which holds its transition states and no
input row.

`secantusd-pg` (debug, tree 02293a75, 2026-11-28) answered the same count,
but its RSS rose 227 MB while it did, about 1.1 KB per joined row. The join
itself streamed (`stream_join.rs`); the ungrouped aggregate over it folded
its rows a 16 MB chunk at a time, counting each row's ENCODED size (about
60 bytes) while it held the decoded one (about 700), so 194,950 rows never
filled a chunk and were all held. Each row now advances the aggregates'
transition states instead (`agg_state.rs`), grouped or not, and no row is
held; the shapes still open are each their own test below.

The server's peak RSS is the kernel's own on Linux (`VmHWM`) and Windows
(`PeakWorkingSetSize`), and is sampled with `ps` on macOS, while the
statement runs, on a server of the test's own: a freed heap is reused, not
returned, so a server that ran one join reads near zero for the next. The
bound, 64 MB, is under a third of what the join held and far above a
streamed join's (its right side plus a batch).
"""

from __future__ import annotations

import hashlib
import subprocess
import sys
import threading
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

SETUP = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 2000) g",
    "create table f (a int, b text)",
    "insert into f select g, 'v' || (g % 10) from generate_series(1, 100) g",
    "create table g2 (a int, b text)",
    "insert into g2 select g, 'v' || (g % 10) from generate_series(1, 2000) g",
    "analyze e",
    "analyze f",
    "analyze g2",
]

BOUND_MB = 64


@pytest.fixture
def own_pg(tmp_path: Path) -> Iterator[Any]:
    """A `secantusd-pg` of this test's own, its tables made."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path / "rust-pg") as server:
        with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
            for s in SETUP:
                c.execute(s)
        yield server


def _rss_mb(pid: int) -> int:
    if sys.platform == "win32":
        # The working set is Windows' resident memory; `ps` there is not
        # the procps one, and its empty answer read as 0 MB -- no rise at
        # all, so every test passed without measuring anything.
        from tests.test_rust_pgserver_slice import _working_set_kb

        return _working_set_kb(pid) // 1024
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    rss = int(out.stdout.strip() or 0) // 1024
    assert rss > 0, f"no RSS reading for {pid}: {out.stdout!r} {out.stderr!r}"
    return rss


def _windows_peak_mb(pid: int) -> int | None:
    """The peak working set Windows keeps for `pid`, which, unlike Linux's,
    cannot be reset: a query that rises past it is measured exactly."""
    if sys.platform != "win32":
        return None
    from tests.test_rust_pgserver_slice import _memory_counters

    return _memory_counters(pid)[2] // 1024


def _reset_peak(pid: int) -> bool:
    """Reset the kernel's record of `pid`'s peak RSS (`VmHWM`) to its
    current RSS, where it keeps one (Linux 4.0 and later)."""
    try:
        Path(f"/proc/{pid}/clear_refs").write_text("5")
    except OSError:
        return False
    return True


def _peak_mb(pid: int) -> int:
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmHWM:"):
            return int(line.split()[1]) // 1024
    raise AssertionError(f"no VmHWM in /proc/{pid}/status")


def _rows_and_rise(server: Any, query: str) -> tuple[list[tuple[Any, ...]], int, int]:
    """`query`'s rows, the server's RSS before it, and its peak rise while
    it ran.

    On Linux the peak is the kernel's own (`VmHWM`, reset just before the
    query), which no spike escapes. Sampling `ps` every 50 ms, as on macOS,
    missed short ones on CI's runner: `array_agg`'s copy of its values for
    the function over it briefly doubles what it holds, and the same test
    read a 95 to 103 MB rise on four snapshots and under 64 MB on the next
    (PR #3488, 2026-12-03), so its backlog item read FIXED?."""
    pid = server.proc.pid
    with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
        before = _rss_mb(pid)
        if _reset_peak(pid):
            rows = c.execute(query).fetchall()
            return rows, before, _peak_mb(pid) - before
        peak = [before]
        peak_before = _windows_peak_mb(pid)
        done = threading.Event()

        def sample() -> None:
            while not done.is_set():
                peak[0] = max(peak[0], _rss_mb(pid))
                done.wait(0.05)

        t = threading.Thread(target=sample, daemon=True)
        t.start()
        try:
            rows = c.execute(query).fetchall()
        finally:
            done.set()
            t.join()
        peak[0] = max(peak[0], _rss_mb(pid))
        peak_after = _windows_peak_mb(pid)
        if peak_before is not None and peak_after is not None and peak_after > peak_before:
            # The high-water mark moved during the query: the query set it.
            peak[0] = max(peak[0], peak_after)
    return rows, before, peak[0] - before


def _assert_bounded(before: int, rise: int, what: str) -> None:
    assert rise < BOUND_MB, (
        f"the server's RSS rose {rise} MB ({before} -> {before + rise} MB) {what}; "
        "PostgreSQL holds only the inner side and the aggregate's states"
    )


@pytest.mark.backlog_fixed("RP-1227")
def test_an_inequality_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`count(*)` over the 194,950 rows of `e.a > f.a` held them all
    (+227 MB): its chunk was counted by the rows' encoded size."""
    rows, before, rise = _rows_and_rise(own_pg, "select count(*) from e join f on e.a > f.a")
    assert rows == [(194950,)]
    _assert_bounded(before, rise, "counting 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_an_aggregate_over_an_equality_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`count(*), sum(e.a)` over the 200,000 rows of `e.b = f.b` (a column
    sum, whose chunks' partials combine exactly) held them too."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select count(*), sum(e.a), max(f.b) from e join g2 f on e.b = f.b where e.a <= 1000",
    )
    assert rows == [(200000, 100100000, "v9")]
    _assert_bounded(before, rise, "summing 200,000 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_sum_of_an_expression_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`sum(e.a + f.a)` was not one of the aggregates the bounded path
    combined, so the join's 200,000 rows were built whole first (+178 MB,
    2026-11-28)."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select count(*), sum(e.a + f.a) from e join g2 f on e.b = f.b where e.a <= 1000",
    )
    assert rows == [(200000, 300200000)]
    _assert_bounded(before, rise, "summing an expression over 200,000 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_grouped_aggregate_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """A GROUP BY over the join held its input whole up to 64 MB ENCODED
    before it sorted, about fifteen times that decoded (+200 MB for ten
    groups, 2026-11-28). It is now hashed, holding states."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select e.b, count(*) from e join f on e.a > f.a group by e.b"
    )
    assert sorted(rows) == [
        ("v0", 19540),
        ("v1", 19450),
        ("v2", 19460),
        ("v3", 19470),
        ("v4", 19480),
        ("v5", 19490),
        ("v6", 19500),
        ("v7", 19510),
        ("v8", 19520),
        ("v9", 19530),
    ]
    _assert_bounded(before, rise, "grouping 194,950 joined rows into ten groups")


@pytest.mark.backlog_fixed("RP-1227")
def test_an_aggregate_over_a_subquery_of_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """A join under a FROM-subquery was not streamed
    (`join_aggregate_source` took a bare `JoinRows`), so the subquery's
    rows were built whole (+150 MB, 2026-11-28)."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select sum(x) from (select e.a + f.a as x from e join f on e.a > f.a) s"
    )
    assert rows == [(209689950,)]
    _assert_bounded(before, rise, "summing a subquery's 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_an_aggregate_over_a_two_table_subquery_does_not_hold_its_rows(own_pg: Any) -> None:
    """A subquery that is itself a two-table join without a WHERE takes the
    narrow join's own path, whose 400,000 rows were built whole (+265 MB,
    2026-11-30). The outer WHERE keeps half (RP-1484)."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select sum(x) from (select e.a as x from e join g2 f on e.b = f.b) s where x <= 1000",
    )
    assert rows == [(100100000,)]
    _assert_bounded(before, rise, "summing a two-table subquery's 400,000 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_filtered_aggregate_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """An aggregate with a FILTER was computed from its rows, all held
    (+218 MB, 2026-11-30)."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select count(*) filter (where e.a > 5) from e join f on e.a > f.a"
    )
    assert rows == [(194940,)]
    _assert_bounded(before, rise, "counting 194,940 of 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_an_aggregate_without_a_state_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`stddev` had no transition state (`agg_state.rs`), so the join's
    rows were held for it (+284 MB, 2026-11-30); it keeps a count and two
    sums, as PostgreSQL does."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select stddev(e.a)::text from e join f on e.a > f.a"
    )
    assert rows == [("563.143537259124",)]
    _assert_bounded(before, rise, "taking a deviation over 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_distinct_aggregate_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`count(distinct e.a)` held the join's rows (+107 MB, 2026-11-30); its
    argument alone is sorted, on disk past a run, as PostgreSQL sorts it
    within `work_mem`."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select count(distinct e.a) from e join f on e.a > f.a"
    )
    assert rows == [(1999,)]
    _assert_bounded(before, rise, "counting the distinct values of 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_an_ordered_set_aggregate_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`percentile_cont` read its WITHIN GROUP values from the rows, all
    held; they are sorted alone, as a DISTINCT aggregate's are."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select percentile_cont(0.5) within group (order by e.a) from e join f on e.a > f.a",
    )
    assert rows == [(1026.0,)]
    _assert_bounded(before, rise, "taking the median of 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_select_over_a_searched_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """A join whose order is searched (RP-919's chain) was not streamed, so
    a select of its 198,835 rows built them all first (+234 MB,
    2026-11-30). Its last join is. Its first rows are PostgreSQL 15.20's."""
    with psycopg.connect(_dsn(own_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("create table c1 (a int, b text)")
        c.execute("insert into c1 select g, 'v' || (g % 10) from generate_series(1, 200) g")
        c.execute("create table zs (a int, b text)")
        c.execute("insert into zs select g, 'x' from generate_series(1, 10) g")
        c.execute("analyze c1")
        c.execute("analyze zs")
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select e.a, e3.a, zs.a from c1 e join c1 e3 on e.a < e3.a join zs on e3.a > zs.a",
    )
    assert len(rows) == 198835
    assert rows[:5] == [(1, 2, 1), (1, 3, 1), (2, 3, 1), (1, 3, 2), (2, 3, 2)]
    _assert_bounded(before, rise, "returning 198,835 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_select_over_four_searched_tables_does_not_hold_its_rows(own_pg: Any) -> None:
    """The search over four to eight tables has its own executor, which
    built the join's 208,980 rows whole as well (+498 MB, 2026-11-30)."""
    with psycopg.connect(_dsn(own_pg) + " dbname=postgres", autocommit=True) as c:
        for name, col, mod in (("jl", "b", 7), ("jr", "c", 5), ("jm", "d", 3), ("jk", "e", 4)):
            key = " primary key" if name in ("jl", "jr") else ""
            c.execute(f"create table {name} (a int{key}, {col} int)")
            c.execute(f"insert into {name} select i, i % {mod} from generate_series(1, 180) i")
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select jl.a, jr.a, jm.a, jk.a from jl join jr on jl.b = jr.c"
        " join jm on jr.a = jm.a join jk on jm.d = jk.e",
    )
    assert len(rows) == 208980
    _assert_bounded(before, rise, "returning 208,980 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_sorted_select_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """An ORDER BY's run was 16 MB of rows counted ENCODED, which held all
    194,950 decoded (+224 MB, 2026-11-30). PostgreSQL 15.20 sorts them on
    disk ("external merge  Disk: 3448kB"), and so does this server now:
    tuplesort's runs, each the Sort's tuple alone."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select e.a, f.a from e join f on e.a > f.a order by e.a, f.a"
    )
    assert len(rows) == 194950
    assert rows[:3] == [(2, 1), (3, 1), (3, 2)]
    _assert_bounded(before, rise, "sorting 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_sorted_select_over_a_searched_chain_does_not_hold_its_rows(own_pg: Any) -> None:
    """A searched three-table chain under ORDER BY was read whole and sorted
    in memory (+236 MB, 2026-11-30; +246 MB on Windows, 2026-12-18). Its
    198,835 rows come out of tuplesort's external merge, each tied row
    where PostgreSQL 15.20's comes (a private cluster: the SHA-256 of
    every row's `repr`, joined by `|`, its first 16 hex digits)."""
    with psycopg.connect(_dsn(own_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("create table e2 (a int, b text)")
        c.execute("insert into e2 select g, 'v' || (g % 10) from generate_series(1, 200) g")
        c.execute("create table zs (a int)")
        c.execute("insert into zs select g from generate_series(1, 10) g")
        c.execute("analyze e2")
        c.execute("analyze zs")
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select e2.a, e3.a, zs.a from e2 join e2 e3 on e2.a < e3.a"
        " join zs on e3.a > zs.a order by e2.a",
    )
    digest = hashlib.sha256("|".join(map(repr, rows)).encode()).hexdigest()[:16]
    assert (len(rows), digest) == (198835, "876b0be1567eb18c")
    _assert_bounded(before, rise, "sorting a searched chain's 198,835 rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_array_agg_over_a_join_holds_only_its_values(own_pg: Any) -> None:
    """`array_agg` kept its values decoded, and copied them for the function
    over it (+110 MB, 2026-11-30, for 194,950 integers). Its state is now
    each value's Datum, as PostgreSQL's `ArrayBuildState` keeps them, and
    the expression over it reads the array where it lies."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select array_length(array_agg(e.a), 1) from e join f on e.a > f.a"
    )
    assert rows == [(194950,)]
    _assert_bounded(before, rise, "collecting 194,950 integers")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_subscript_of_array_agg_over_a_join_holds_only_its_values(own_pg: Any) -> None:
    """A subscript copied the array it read, twice: the row's value, then
    the array without its bounds (+86 MB, 2026-12-18). PostgreSQL 15.20
    answers (2, 2000)."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select (array_agg(e.a))[1], (array_agg(e.a))[194950] from e join f on e.a > f.a",
    )
    assert rows == [(2, 2000)]
    _assert_bounded(before, rise, "subscripting an array of 194,950 integers")


@pytest.mark.backlog_fixed("RP-2133")
def test_columns_over_a_subquerys_array_hold_it_once(own_pg: Any) -> None:
    """Each select-list expression over a FROM subquery's column copied the
    row's value to read it, and the copies of an `array_agg` of 194,950
    integers were held together: +86 MB for three such columns, +65 MB for
    the two `test_a_subscript_of_array_agg_over_a_join_holds_only_its_values`
    reads (2026-12-19), PostgreSQL's Vars reading the row's slot in place.
    PostgreSQL 15.20 answers (194950, True, 194950)."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select cardinality(x), x[1] is not null, array_length(x, 1)"
        " from (select array_agg(e.a) x from e join f on e.a > f.a) s",
    )
    assert rows == [(194950, True, 194950)]
    _assert_bounded(before, rise, "reading an array of 194,950 integers in three columns")


@pytest.mark.backlog_fixed("RP-1227")
def test_string_agg_over_a_join_holds_only_its_text(own_pg: Any) -> None:
    """`string_agg` kept every value, and then a document of each (+120 MB,
    2026-11-30). Its state is now the text made so far, as
    `string_agg_transfn` appends to its StringInfo. The length and MD5 are
    PostgreSQL 15.20's (a private cluster)."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select length(string_agg(e.a::text, ',')), md5(string_agg(e.a::text, ','))"
        " from e join f on e.a > f.a",
    )
    assert rows == [(875012, "7d64793e634953b3a4a7c4a6b7a09722")]
    _assert_bounded(before, rise, "joining 194,950 texts")


@pytest.mark.backlog_fixed("RP-1227")
@pytest.mark.parametrize("func", ["json_agg", "jsonb_agg"])
def test_json_agg_over_a_join_holds_only_its_elements(own_pg: Any, func: str) -> None:
    """`json_agg` and `jsonb_agg` kept every value, and then a document of
    each (+162 MB, 2026-11-30). `json_agg`'s state is now the array's text,
    as `json_agg_transfn` keeps it, and `jsonb_agg`'s the parsed elements.
    The length and MD5 are PostgreSQL 15.20's (a private cluster)."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        f"select length({func}(e.a)::text), md5({func}(e.a)::text) from e join f on e.a > f.a",
    )
    assert rows == [(1069963, "ef25871e8146907d8dacca67ab4a9972")]
    _assert_bounded(before, rise, f"collecting {func} of 194,950 integers")


@pytest.mark.backlog_fixed("RP-1227")
def test_a_money_sum_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`sum(money)` was the aggregate left without a transition state
    (`agg_state.rs`), so the join's rows were held for it (+119 MB,
    2026-11-30). Its state is now its cents, as `cash_pl` adds them."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select sum(e.a::money)::text from e join f on e.a > f.a"
    )
    assert rows == [("$199,928,300.00",)]
    _assert_bounded(before, rise, "summing 194,950 joined amounts of money")
