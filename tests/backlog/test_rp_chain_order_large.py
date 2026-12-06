"""The order of a three-way chain's rows over larger tables (found while
working RP-1114).

Both shapes are measured on PostgreSQL 15.20 (a private cluster,
2026-11-27), over tables never analysed:

- `t5 z LEFT JOIN (u1 x JOIN t4 y ON x.b = y.b) ON z.b = x.a` with `t5`
  300 rows, `u1` 1,000 and `t4` 3,000 is a Hash Left Join of `z` over a
  Hash of the Merge Join of `x` and `y`, whose 428,800 rows outgrow
  `work_mem` while the table is built: `Buckets: 262144 (originally
  16384)  Batches: 4 (originally 1)` (`ExecHashIncreaseNumBatches` moves
  rows out to batch files as it goes), so a key's rows come out in another
  order than one table holding them all.
- `u1 x JOIN t4 y ON x.b = y.b LEFT JOIN t5 z ON z.b = x.a` with `u1` 3,000
  rows, `t4` 300 and `t5` 3,000 is a Merge Join of `y` with a Hash Right
  Join of `z` and `x`. The search planned it so; the rows came out in
  another order because `t5`'s sequential scan did not read the heap in
  ctid order (RP-1170): a short row the free space map put back on an
  earlier page (`zwww643` at `(2,128)`, after `(2,127)`'s row 387) was
  read where it was inserted.

- `u1 x LEFT JOIN t5 z ON z.b = x.a` alone, 3,000 rows each (2026-11-29),
  is a Hash Right Join hashing `x`, whose rows outgrow the buckets their
  estimate sized: the table's chains are rebuilt chunk by chunk
  (`ExecHashIncreaseNumBuckets`), so the order follows each tuple's size
  (RP-1335).

- `t5 z FULL JOIN (u1 x JOIN t4 y ON x.b = y.b) ON z.b = x.a` over the
  first shape's tables (2026-11-29) is a Hash Full Join over the same
  batched table: each batch's unmatched pair rows come out after its
  probes.

Each run is in a database of its own, in a transaction it rolls back, so
no table is ever analysed.
"""

from __future__ import annotations

import hashlib
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


def _setup(n4: int, n5: int, n1: int) -> list[str]:
    return [
        "create table t4 (a int, b int, c text)",
        "insert into t4 select case when g % 9 = 0 then null else g % 500 end, g % 7,"
        f" 'x' || g from generate_series(1, {n4}) g",
        "create table t5 (a int, b int, c text)",
        "insert into t5 select case when g % 9 = 0 then null else g % 3 end, g % 7,"
        f" 'z' || repeat('w', g % 40) || g from generate_series(1, {n5}) g",
        "create table u1 (a int primary key, b int, c text)",
        f"insert into u1 select g, g % 5, 'u' || g from generate_series(1, {n1}) g",
    ]


def _digest(rows: list[tuple]) -> str:
    """The rows' order as one SHA-256, each row's `repr` a line."""
    return hashlib.sha256("\n".join(map(repr, rows)).encode()).hexdigest()


def _rows(server: Any, setup: list[str], query: str) -> list[tuple]:
    with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp_chain_large")
        c.execute("create database rp_chain_large")
    with psycopg.connect(_dsn(server) + " dbname=rp_chain_large") as c:
        try:
            for s in setup:
                c.execute(s)
            return c.execute(query).fetchall()
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-1169")
def test_a_hash_table_that_grows_batches_returns_a_keys_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """The rows of `x.c = 'u1'` came out in the order PostgreSQL 15.20
    returns them once the table's batch doubling was modelled
    (`hash_batches`); the whole 110,681 rows matched in order too."""
    rows = _rows(
        rust_pg,
        _setup(3000, 300, 1000),
        "select x.c, y.c, z.c from t5 z left join (u1 x join t4 y on x.b = y.b) on z.b = x.a",
    )
    assert len(rows) == 110681
    u1 = [r[1] for r in rows if r[0] == "u1"]
    assert len(u1) == 18447
    assert u1[:10] == [
        "x2136",
        "x862",
        "x2143",
        "x2878",
        "x855",
        "x2150",
        "x848",
        "x2157",
        "x2983",
        "x841",
    ]
    assert _digest(rows) == "7ca3a52993abd25cb20b891bb5460adeb8dfe8cae883fbf7194f1817460bd8c1"


@pytest.mark.backlog_fixed("RP-1169")
def test_a_table_split_into_32_batches_returns_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """At `work_mem = '1MB'` PostgreSQL 15.20's table of the same pair
    ends at `Buckets: 65536 (originally 16384)  Batches: 32 (originally
    1)`, batches doubling again as later batches reload: the 110,681 rows
    came out in its order."""
    rows = _rows(
        rust_pg,
        [*_setup(3000, 300, 1000), "set work_mem = '1MB'"],
        "select x.c, y.c, z.c from t5 z left join (u1 x join t4 y on x.b = y.b) on z.b = x.a",
    )
    assert len(rows) == 110681
    assert _digest(rows) == "deed64b6be06ea861302f238e0897154050f8b016bbdc7bf1d411447809da58f"


@pytest.mark.backlog_fixed("RP-1170")
def test_a_left_chain_over_larger_tables_returns_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """The first rows came out in the order PostgreSQL 15.20 returns them
    once a sequential scan read `t5` in ctid order; the whole 238,311 rows
    matched in order too."""
    rows = _rows(
        rust_pg,
        _setup(300, 3000, 3000),
        "select x.c, y.c, z.c from u1 x join t4 y on x.b = y.b left join t5 z on z.b = x.a",
    )
    assert len(rows) == 238311
    assert rows[:6] == [
        ("u5", "x14", "z" + "w" * 26 + "586"),
        ("u5", "x14", "z" + "w" * 19 + "1699"),
        ("u5", "x14", "z" + "w" * 18 + "978"),
        ("u1190", "x14", None),
        ("u5", "x14", "zwwwww285"),
        ("u1930", "x14", None),
    ]


@pytest.mark.backlog_fixed("RP-1170")
def test_a_row_the_free_space_map_puts_on_an_earlier_page_is_scanned_there(
    rust_pg: Any,
) -> None:
    """`t5`'s 3,000 rows of varying length leave page 2 with room for a
    short row once a longer one has gone past it to page 3; the free space
    map hands it back when page 3 is full, so `zwww643` sits at `(2,128)`
    and a sequential scan reads it after row 387, as PostgreSQL 15.20 does
    (a private cluster, 2026-11-29)."""
    rows = _rows(rust_pg, _setup(300, 3000, 3000), "select ctid::text, c from t5")
    assert len(rows) == 3000
    i = [r[1] for r in rows].index("zwww643")
    assert i == 387
    assert rows[i - 1 : i + 2] == [
        ("(2,127)", "z" + "w" * 27 + "387"),
        ("(2,128)", "zwww643"),
        ("(3,1)", "z" + "w" * 28 + "388"),
    ]


@pytest.mark.backlog_fixed("RP-1335")
def test_a_two_table_hash_right_join_over_a_grown_table_returns_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """`u1 x LEFT JOIN t5 z ON z.b = x.a` (3,000 rows each) is a Hash Right
    Join hashing `x`, whose 3,000 rows outgrow the 2,048 buckets its
    estimate of 2,040 sized (`Buckets: 4096 (originally 2048)`): the probes
    come out in `z`'s scan order and the 2,994 rows nothing matched after
    them, in the grown table's order (PostgreSQL 15.20, a private cluster,
    2026-11-29). The rows nothing matched came out grouped by `x` as
    written until RP-1335 rebuilt the grown table's chains."""
    rows = _rows(
        rust_pg,
        _setup(300, 3000, 3000),
        "select x.c, z.c from u1 x left join t5 z on z.b = x.a",
    )
    assert len(rows) == 5566
    assert rows[:8] == [
        ("u1", "zw1"),
        ("u2", "zww2"),
        ("u3", "zwww3"),
        ("u4", "zwwww4"),
        ("u5", "zwwwww5"),
        ("u6", "zwwwwww6"),
        ("u1", "zwwwwwwww8"),
        ("u2", "zwwwwwwwww9"),
    ]
    unmatched = [i for i, r in enumerate(rows) if r[1] is None]
    assert len(unmatched) == 2994
    assert unmatched[0] == 2572
    assert rows[2572:2578] == [
        ("u251", None),
        ("u2848", None),
        ("u2026", None),
        ("u2409", None),
        ("u264", None),
        ("u2024", None),
    ]
    assert _digest(rows) == "714b752329218f4125561c535e18d1711ee1551607923af8a000e1a70a1bbe83"


@pytest.mark.backlog_fixed("RP-1335")
@pytest.mark.parametrize(
    ("query", "count", "digest"),
    [
        # Another target list: `x`'s tuples hold (a, c), sized otherwise.
        (
            "select x.a, x.c, z.c from u1 x left join t5 z on z.b = x.a",
            5566,
            "642db799a9ba672bc3cacaa664a73fc14ea65d0c91ef59599b3fa901429963d6",
        ),
        # Two clauses: the keys' hashes combined, both in the tuple.
        (
            "select x.c, z.c from u1 x left join t5 z on z.b = x.a and z.a = x.b",
            3521,
            "134ec216049fde8fcda8511bc88c1173f7976fac91c842b9222bb63870b40106",
        ),
        # A Hash Full Join hashing `x`.
        (
            "select x.c, z.c from u1 x full join t5 z on z.b = x.a",
            5994,
            "910747d8d22f2a0714f908160d86233147ec2602869cc7e609e4058e7820bada",
        ),
        # Its WHERE is a filter above the join: `x.b` is in the tuple too.
        (
            "select x.c, z.c from u1 x full join t5 z on z.b = x.a where x.b < 4 or x.b is null",
            4966,
            "454963051e320072681a3c79177d35deb97edbb71e292eec1f556e5431ca051d",
        ),
    ],
)
def test_a_grown_hash_table_of_one_table_returns_rows_in_postgres_order(
    rust_pg: Any, query: str, count: int, digest: str
) -> None:
    """Each hashes `u1`'s 3,000 rows into a table that grew (`Buckets: 4096
    (originally 2048)`), and returned its rows in another order than
    PostgreSQL 15.20 (a private cluster, 2026-12-02) until RP-1335."""
    rows = _rows(rust_pg, _setup(300, 3000, 3000), query)
    assert len(rows) == count
    assert _digest(rows) == digest


@pytest.mark.backlog_fixed("RP-1333")
def test_a_full_chain_over_a_batched_pair_returns_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """The first rows, and where the unmatched pair rows begin, came out in
    the order PostgreSQL 15.20 returns them (a private cluster, 2026-11-29)
    once `z FULL JOIN (x JOIN y)` was searched as the chain `(x JOIN y)
    FULL JOIN z` (`right_chain`): a Hash Full Join hashing the Merge Join
    of `x` and `y`, its table split into batches. The general search had
    hashed `y` and kept no tuple layout for the FULL step, so its table
    never split and every unmatched row came last. The whole 536,908 rows
    matched in order too (2026-12-02)."""
    rows = _rows(
        rust_pg,
        _setup(3000, 300, 1000),
        "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b) on z.b = x.a",
    )
    assert len(rows) == 536908
    assert rows[:6] == [
        ("u1", "x2136", "zw1"),
        ("u1", "x862", "zw1"),
        ("u1", "x2143", "zw1"),
        ("u1", "x2878", "zw1"),
        ("u1", "x855", "zw1"),
        ("u1", "x2150", "zw1"),
    ]
    # Batch 0's unmatched pair rows come out after its probes.
    unmatched = [i for i, r in enumerate(rows) if r[2] is None]
    assert len(unmatched) == 426227
    assert unmatched[0] == 36894
    assert _digest(rows) == "3a5d0526b757258f3597aaed55e9f3a46ae29b07e26196df874d81ac296e97c4"


@pytest.mark.backlog_fixed("RP-1333")
@pytest.mark.parametrize(
    ("query", "count", "digest"),
    [
        (
            "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b) on z.b = x.a",
            1295,
            "2d1c65f4a3e395aabc4a91b1ef1dc464455b8bcbfb58ea7ee792270053f883bf",
        ),
        # The FULL join's clause on the pair's other table.
        (
            "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b) on z.a = y.b",
            9806,
            "19eb03aa0de2c8b0a4b220334f8f0b629921b5326d889cfb9c834a1332a83deb",
        ),
        # A WHERE above it.
        (
            "select z.c, x.c from t5 z full join (u1 x join t4 y on x.b = y.b)"
            " on x.a = z.b where y.a < 100 or y.a is null",
            1295,
            "0c9c5689acbee1272c5aa24433b5af30c16f6dcd6a9cc66df44fe49d64631610",
        ),
        # Every column, the written table first.
        (
            "select * from t5 z full join (u1 x join t4 y on x.b = y.b) on z.b = x.a",
            1295,
            "bb19c54103b692fd9a6ee43538e547e7f4e623586ad8938235eb6f081e209795",
        ),
        # A Merge Full Join that costs the same either way round: the side
        # written first is outer (`make_join_rel` weighs it first), so the
        # two orders differ.
        (
            "select x.c, y.c, z.c from t4 y full join (u1 x join t5 z on x.a = z.b) on y.b = x.b",
            476,
            "be6efdc5f0659304a33863a764444c14ad2b404d14ff7ac155d8f5b483ed614b",
        ),
        (
            "select x.c, y.c, z.c from (u1 x join t5 z on x.a = z.b) full join t4 y on y.b = x.b",
            476,
            "5d2a16d456edd270c1d938a29c2b1d34c290732456d6e59aba2ae23127f74468",
        ),
        (
            "select y.c, z.c from t4 y full join (u1 x join t5 z on x.a = z.b) on y.a = z.a",
            110,
            "7da178f4a526d9a59ac066aedb427b5c198d802406d4b58b64e4d6723b1d5d8e",
        ),
    ],
)
def test_a_full_join_to_a_pair_returns_rows_in_postgres_order(
    rust_pg: Any, query: str, count: int, digest: str
) -> None:
    """`z FULL JOIN (x JOIN y)` over small tables, searched as the chain
    with `z` kept as its first side, returns PostgreSQL 15.20's order (a
    private cluster, 2026-12-02); each matched before RP-1333 moved them
    to the chain's search, and the tie of the fifth was lost while `z`
    was not kept first."""
    rows = _rows(rust_pg, _setup(60, 60, 100), query)
    assert len(rows) == count
    assert _digest(rows) == digest


@pytest.mark.backlog_fixed("RP-1761")
@pytest.mark.parametrize(
    "query",
    [
        "select x.c, y.c, z.c from t4 y full join (u1 x join t5 z on x.a = z.b) "
        "on y.b = x.b limit 7",
        "select x.c, y.c, z.c from (u1 x join t5 z on x.a = z.b) full join t4 y "
        "on y.b = x.b limit 7",
    ],
)
def test_a_limit_over_a_full_join_to_a_pair_returns_postgres_rows(rust_pg: Any, query: str) -> None:
    """PostgreSQL 15.20 (a private cluster, 2026-12-02) plans either form
    as a Limit over a Hash Full Join hashing `y`, its outer the pair as a
    Nested Loop of `z` and a Materialize of `x`, and returns these seven
    rows for both. This server ran the Hash Join of the pair instead
    (RP-1761): the LIMIT search declined any FULL join beside a
    parameterized scan, here `u1_pkey` probed by `z`, though that scan's
    parameterization is resolved inside the pair, below the FULL join."""
    rows = _rows(rust_pg, _setup(60, 60, 100), query)
    assert rows == [
        ("u1", "x57", "zw1"),
        ("u1", "x50", "zw1"),
        ("u1", "x43", "zw1"),
        ("u1", "x36", "zw1"),
        ("u1", "x29", "zw1"),
        ("u1", "x22", "zw1"),
        ("u1", "x15", "zw1"),
    ]


@pytest.mark.backlog_fixed("RP-1762")
def test_a_full_join_to_a_pair_with_an_on_filter_returns_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """PostgreSQL 15.20 (a private cluster, 2026-12-02) hashes the Merge
    Join of `x` and `y` under the Hash Full Join, `Join Filter: (z.a >
    0)`, and returns its 1,154 rows in this order. This server did too
    once the three-table search weighed a FULL join with a join filter,
    as hash full joins only (2026-12-06)."""
    rows = _rows(
        rust_pg,
        _setup(60, 60, 100),
        "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b)"
        " on z.b = x.a and z.a > 0",
    )
    assert len(rows) == 1154
    assert rows[:4] == [
        ("u1", "x1", "zw1"),
        ("u1", "x57", "zw1"),
        ("u1", "x22", "zw1"),
        ("u1", "x43", "zw1"),
    ]
    assert _digest(rows) == "b2aebfdcbaa383a8595b5da377a158a2b13f06563e7acc30cc654ae789b0fac5"


@pytest.mark.backlog_fixed("RP-1762")
@pytest.mark.parametrize(
    ("query", "count", "digest"),
    [
        # Written with the pair first.
        (
            "select x.c, y.c, z.c from (u1 x join t4 y on x.b = y.b) full join t5 z"
            " on z.b = x.a and z.a > 0",
            1154,
            "b2aebfdcbaa383a8595b5da377a158a2b13f06563e7acc30cc654ae789b0fac5",
        ),
        # The filter on the pair's side of the clause.
        (
            "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b)"
            " on z.b = x.a and x.b > 1",
            1129,
            "ca3a3b8ef272915882cec670f8beca3b8e3faa11af967b39103322d1add72173",
        ),
        # The filter reading the pair's other table: the FULL join joins
        # the pair whole.
        (
            "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b)"
            " on z.b = x.a and z.a < y.a",
            1200,
            "9d7d2ba04c5e90061673f318a2e60e51207aac6ab8ac5afb86ee83cab633e77e",
        ),
        # The clause on the pair's other table, the filter on text.
        (
            "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b)"
            " on z.a = y.b and z.c <> 'zw1'",
            9627,
            "70db5dae1db78608958542e71e929cfe4bd160f5d234a9e927696d9e725a079e",
        ),
        # Every column.
        (
            "select * from t5 z full join (u1 x join t4 y on x.b = y.b) on z.b = x.a and z.a > 0",
            1154,
            "96d55beac78371962f07b230c09ce2d0acc920226e7bc871ce74ffe634bc6000",
        ),
        # The other pair, a Merge Join of `x` and `z`.
        (
            "select x.c, y.c, z.c from t4 y full join (u1 x join t5 z on x.a = z.b)"
            " on y.b = x.b and y.a > 3",
            404,
            "5232cfe608fa1e54102efa6e43934ac88c0a5ab86fc15c7bf9e26ca498199e2c",
        ),
        # A LEFT join to the pair (a RIGHT join atop it, `right_chain`),
        # its ON reading the pair's other table: a Hash Left Join hashing
        # the Merge Join of `x` and `y`.
        (
            "select x.c, y.c, z.c from t5 z left join (u1 x join t4 y on x.b = y.b)"
            " on z.b = x.a and z.a < y.a",
            368,
            "a5b6b5aa7d0f9c31cf97bec44e4c70f92557d3138aed5833af83c90cbeabb195",
        ),
    ],
)
def test_a_join_to_a_pair_with_an_on_filter_returns_rows_in_postgres_order(
    rust_pg: Any, query: str, count: int, digest: str
) -> None:
    """A FULL join, or a LEFT one, of a table and a pair with a join filter
    in its ON returns PostgreSQL 15.20's order (a private cluster,
    2026-12-06): each a hash join over the pair as the three-table search
    plans it. Each came out in another order before."""
    rows = _rows(rust_pg, _setup(60, 60, 100), query)
    assert len(rows) == count
    assert _digest(rows) == digest


@pytest.mark.backlog("RP-2101")
def test_a_batched_full_join_to_a_pair_with_an_on_filter_returns_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """Over the first shape's larger tables PostgreSQL 15.20 (a private
    cluster, 2026-12-06) hashes the Merge Join of `x` and `y` under the
    Hash Full Join, `Join Filter: (z.a > 0)`, its table split into
    batches, and returns its 500,114 rows in this order: batch 0's
    unmatched pair rows after its probes."""
    rows = _rows(
        rust_pg,
        _setup(3000, 300, 1000),
        "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b)"
        " on z.b = x.a and z.a > 0",
    )
    assert len(rows) == 500114
    assert rows[:4] == [
        ("u1", "x2136", "zw1"),
        ("u1", "x862", "zw1"),
        ("u1", "x2143", "zw1"),
        ("u1", "x2878", "zw1"),
    ]
    unmatched = [i for i, r in enumerate(rows) if r[2] is None]
    assert len(unmatched) == 426227
    assert unmatched[0] == 24482
    assert _digest(rows) == "7dbbe916a70ea81a48885b78304d92d0fc928f868d6687439d68664ec28836ce"


@pytest.mark.backlog("RP-2102")
def test_a_full_pair_with_an_on_filter_under_an_inner_join_returns_rows_in_postgres_order(
    rust_pg: Any,
) -> None:
    """The inner join above, strict on `x`, reduces the FULL join to a
    LEFT one (`reduce_outer_joins`), whose filter on its nullable side
    goes to `y`'s scan: PostgreSQL 15.20 (a private cluster, 2026-12-06)
    plans a Hash Left Join of the Hash Join of `z` and `x` over a Hash of
    `y` (`Seq Scan on t4 y`, rows=400) and returns its 390 rows in this
    order."""
    rows = _rows(
        rust_pg,
        _setup(60, 60, 100),
        "select x.c, y.c, z.c from (u1 x full join t4 y on x.b = y.b and y.a > 2)"
        " join t5 z on z.b = x.a",
    )
    assert len(rows) == 390
    assert _digest(rows) == "702c63a8c3995ee7fff6564a115ccd564b4a408f707df051506279f3ffe58778"


@pytest.mark.backlog("RP-2103")
@pytest.mark.parametrize(
    ("query", "count", "digest"),
    [
        # A Hash Left Join of the pair's Merge Join over a Hash of `z`.
        (
            "select x.c, y.c, z.c from (u1 x join t4 y on x.b = y.b) left join t5 z"
            " on z.b = x.a and z.a < y.a",
            1186,
            "af3dc38e4834d31630f698b4d6199f5cba8324c01a530b9c2a57805c70ef56c3",
        ),
        # A Merge Join of the Hash Join of `z` and `x` with `y`, `Join
        # Filter: (z.a < y.a)` at the top.
        (
            "select x.c, y.c, z.c from (u1 x join t4 y on x.b = y.b) join t5 z"
            " on z.b = x.a and z.a < y.a",
            354,
            "9b00a144213afa0acff1018c1f829d867bd2f502278586b0dbc3e5136ba0b880",
        ),
    ],
)
def test_a_join_whose_on_reads_three_tables_returns_rows_in_postgres_order(
    rust_pg: Any, query: str, count: int, digest: str
) -> None:
    """An inner join, or a LEFT join preserving the pair, whose ON reads
    all three tables: PostgreSQL 15.20 (a private cluster, 2026-12-06)
    returns its rows in this order."""
    rows = _rows(rust_pg, _setup(60, 60, 100), query)
    assert len(rows) == count
    assert _digest(rows) == digest


@pytest.mark.backlog("RP-2105")
def test_a_limit_over_a_full_join_to_a_pair_with_an_on_filter_returns_postgres_rows(
    rust_pg: Any,
) -> None:
    """PostgreSQL 15.20 (a private cluster, 2026-12-06) plans a Limit over
    a Hash Full Join hashing `z`, `Join Filter: (z.a > 0)`, its outer the
    pair as a Nested Loop of `x` and a Materialize of `y`, and returns
    these five rows."""
    rows = _rows(
        rust_pg,
        _setup(60, 60, 100),
        "select x.c, y.c, z.c from t5 z full join (u1 x join t4 y on x.b = y.b)"
        " on z.b = x.a and z.a > 0 limit 5",
    )
    assert rows == [
        ("u1", "x1", "zwwwwwwwwww50"),
        ("u1", "x1", "zwww43"),
        ("u1", "x1", "zwwwwwwwwwwwwwwwwwwwwwwwwwwwww29"),
        ("u1", "x1", "zwwwwwwwwwwwwwwwwwwwwww22"),
        ("u1", "x1", "zwwwwwwww8"),
    ]
