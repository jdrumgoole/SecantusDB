"""EXPLAIN's costs, rows and widths on the Rust PG server (RP-314 and the
plan node kinds filed after it).

Joe decided on 2026-11-02 to withdraw the "Scope decision -- EXPLAIN" that
printed every cost as zero: each plan node prints PostgreSQL's estimate.
The first slice prices a plan that is one relation's sequential scan (user
tables and catalogs alike); each other node kind is its own item with a
scenario here, asserting PostgreSQL 15.19's plan.

Every scenario runs in a database of its own as `createdb` makes it, in a
transaction it rolls back. A rolled-back CREATE TABLE still leaves dead
catalog tuples, which grow a catalog's heap and so its estimate: measure on
a private, freshly initdb'd PostgreSQL 15.19 cluster (locale en_US.UTF-8),
never the shared reference, by running this file as a script:

    PYTHONPATH=. python tests/backlog/test_rp_explain_costs.py \
        "host=127.0.0.1 port=5499 user=postgres"

which prints each scenario that differs from what is written here.
"""

from __future__ import annotations

import hashlib
import sys
from typing import Any

import psycopg
import pytest
from psycopg.types.string import TextLoader

from tests.backlog.test_rp_batch26 import _dsn

# A table never analysed, and two that are.
_E = ["create table e (a int, b text)"]
_ANALYSED = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table k (a int primary key, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
    "analyze k",
]

# Those, and two smaller tables, one of them repeating its keys, for a
# comma join's search (RP-1322).
_COMMA = _ANALYSED + [
    "create table f (a int, b text, c int)",
    "insert into f select (g * 7) % 500, 'w' || (g % 50), g % 100 from generate_series(1, 500) g",
    "create table s (a int, c int)",
    "insert into s select g * 3, g % 10 from generate_series(1, 60) g",
    "analyze f",
    "analyze s",
]

# Those, and two tables of 500 and of 10 rows a key, where a join on a
# further equality hashes (RP-1316).
_REPEATED_KEYS = _ANALYSED + [
    "create table d (a int, b text)",
    "insert into d select g % 2, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table d5 (a int, b text)",
    "insert into d5 select g % 100, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze d",
    "analyze d5",
]

# Those, and tables whose join on two or three equalities has one a WHERE
# constant fixes (RP-1320), and one whose primary key holds two of them.
_CLASS_JOINS = _ANALYSED + [
    "create table d1 (a int, b int)",
    "insert into d1 select g % 2, g from generate_series(1, 1000) g",
    "create table d2 (a int, b int)",
    "insert into d2 select g % 2, g from generate_series(1, 1000) g",
    "create table e5 (a int, b text, c int)",
    "insert into e5 select g % 100, 'v' || (g % 10), g % 7 from generate_series(1, 1000) g",
    "create table k5 (a int, b text, c int)",
    "insert into k5 select g % 100, 'v' || (g % 10), g % 7 from generate_series(1, 1000) g",
    "analyze d1",
    "analyze d2",
    "analyze e5",
    "analyze k5",
]
_CLASS_INDEXED = [
    "create table pk (a int, b int, c int, primary key (a, b))",
    "insert into pk select g / 100, g % 100, g % 7 from generate_series(0, 9999) g",
    "analyze pk",
]

# Those, and a table with no index, for a join's repeated equalities
# (RP-1314).
_REPEATED = _ANALYSED + [
    "create table f (a int, b text)",
    "insert into f select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze f",
]

# Those, and one whose columns no other table has.
_BARE = _ANALYSED + [
    "create table g (x int, y text)",
    "insert into g select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze g",
]

# Two tables of types whose `=` is not mergejoinable (RP-1631).
_UNMERGEABLE = ["create table x1 (x xid, b box)", "create table x2 (x xid, b box)"]

# Those, and a table of ten rows a key and one of four, for the counts of
# a class-constant join's scans (RP-1303).
_CLASS_COUNTS = _ANALYSED + [
    "create table m (a int, b text)",
    "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
    "create table w (a int, b text)",
    "insert into w select g % 5, 'w' || g from generate_series(1, 20) g",
    "create table ix (a int, b text)",
    "insert into ix select g % 100, 'v' || g from generate_series(1, 1000) g",
    "create index ix_a on ix (a)",
    "analyze m",
    "analyze w",
    "analyze ix",
]

# Those, and a table with a boolean column (RP-1547, RP-1550), or a second
# one with no index (RP-1300, RP-1548, RP-1549).
_BOOLEAN = _ANALYSED + [
    "create table d (a int, b text, t bool)",
    "insert into d select g, 'v' || (g % 10), g % 2 = 0 from generate_series(1, 1000) g",
    "analyze d",
]
_UNINDEXED_PAIR = _ANALYSED + [
    "create table e2 (a int, b text)",
    "insert into e2 select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e2",
]

# Those, and two with a secondary index, one of two columns (RP-1301).
_EXPR_INDEXED = _ANALYSED + [
    "create table x (a int, b text, c int)",
    "insert into x select g % 50, 'v' || (g % 10), g from generate_series(1, 5000) g",
    "create index x_a on x (a)",
    "analyze x",
    "create table ac (a int, c int, b text)",
    "insert into ac select g, g % 7, 'v' || (g % 10) from generate_series(1, 2000) g",
    "create index ac_ac on ac (a, c)",
    "analyze ac",
]

# A table with a primary key and one with no index, never analysed
# (RP-1553).
_NEVER_KEYED = [
    "create table u (a int primary key, b text)",
    "insert into u select g, 'v' from generate_series(1, 100) g",
    "create table w (a int, b text)",
    "insert into w select g, 'v' from generate_series(1, 100) g",
]

# Those, and a table with a partial index (RP-1412), one with an index on
# its text column (RP-1413).
_PARTIAL_INDEX = _ANALYSED + [
    "create table p (a int, b text)",
    "insert into p select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create index p_part on p (a) where b = 'v1'",
    "analyze p",
]
_INDEXED_TEXT = _ANALYSED + [
    "create table i (a int, b text)",
    "insert into i select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create index i_b on i (b)",
    "analyze i",
]

# Those, and a table large enough for its indexes to win, yet inside
# ANALYZE's 30,000-row sample, so its statistics are exact (RP-440).
_INITPLAN_INDEXED = _ANALYSED + [
    "create table g (a int primary key, b text, c int)",
    "insert into g select n, 'v' || (n % 10), n % 1000 from generate_series(1, 20000) n",
    "create index g_c on g (c)",
    "analyze g",
]

# Those, and tables small enough for a plain nested loop to win, a keyed
# one of 20,000 rows, one of ten keys and one with a repeated index
# (RP-1317, RP-1613 to RP-1617).
_LEFT_PROBES = (
    _ANALYSED
    + [
        "create table t (a int, b text)",
        "insert into t values (1, 'x'), (2, 'y'), (5000, 'z')",
        "create table t2 (a int primary key, b text)",
        "insert into t2 values (1, 'x'), (2, 'y'), (3, 'z')",
        "create table u (a int, b text)",
        "insert into u values (1, 'x'), (2, 'y'), (2, 'z')",
        "create table n (a int, b text)",
        "insert into n select case when g % 2 = 0 then g end, 'x' || g"
        " from generate_series(1, 20) g",
        "create table m (a int, b text)",
        "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
        "create table big (a int primary key, b text)",
        "insert into big select g, 'v' || (g % 10) from generate_series(1, 20000) g",
        "create table ix (a int, b text)",
        "insert into ix select g % 100, 'v' || g from generate_series(1, 1000) g",
        "create index ix_a on ix (a)",
    ]
    + [f"analyze {t}" for t in ("t", "t2", "u", "n", "m", "big", "ix")]
)

# A table whose columns' comparisons lower to several arms (RP-1416).
_SEVERAL_ARMS = [
    "create table m (c numeric, d timestamp, f float8)",
    "insert into m select g % 10, timestamp '2020-01-01' + (g % 10) * interval '1 day', g % 10"
    " from generate_series(1, 1000) g",
    "analyze m",
]

# A table of 1,000 rows 72 to 95 bytes wide, the text in no order the
# scan reads it in (RP-1296).
_WIDE = [
    "create table w (a int, b text)",
    "insert into w select g, repeat('x', 50 + g % 20) || g from generate_series(1, 1000) g",
    "analyze w",
]

# Those, a table unique on a plain unique index, one keyed on a bigint,
# and a view over `k` (RP-1060).
_REMOVABLE = _ANALYSED + [
    "create table u (a int, b text)",
    "create unique index u_a on u (a)",
    "insert into u select g, 'x' from generate_series(1, 1000) g",
    "create table h (a bigint primary key, b text)",
    "create view kv as select * from k",
    "analyze u",
    "analyze h",
]

# Those, and views over `k`: one renaming a column under a WHERE, one
# fixing `u.a` in its WHERE, one over another view, and one marked
# `security_barrier`, which is never pulled up (RP-1106).
_PULLED = _REMOVABLE + [
    "create view kw as select a as x, b from k where b = 'v1'",
    "create view uv as select * from u where a = 3",
    "create view kv2 as select a as z from kv",
    "create view kvs as select * from k",
    "alter view kvs set (security_barrier)",
]

# Those, and tables keyed on a bigint column, unique (`h`) and not (`g`),
# and one of a float8 (`f`), for comparisons across types (RP-411, RP-1307).
_CROSS_TYPE = _ANALYSED + [
    "create table g (a bigint, b text)",
    "insert into g select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table h (a bigint primary key, b text)",
    "insert into h select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table f (a float8, b text)",
    "insert into f select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze g",
    "analyze h",
    "analyze f",
]

# Those, and tables keyed on a numeric, a real, a varchar, a unique float8
# and thirty rows of an integer, for comparisons that coerce a side
# (RP-411, RP-1490, RP-1491, RP-1492).
_COERCED = _CROSS_TYPE + [
    "create table n (a numeric, b text)",
    "insert into n select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table r (a real, b text)",
    "insert into r select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table s (a smallint, b varchar(20))",
    "insert into s select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table fu (a float8 primary key, b text)",
    "insert into fu select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table t (a int)",
    "insert into t select g from generate_series(1, 30) g",
    "analyze n",
    "analyze r",
    "analyze s",
    "analyze fu",
    "analyze t",
]

# Two tables of ten rows never analysed (RP-1019): the planner sizes each
# at its default 1,270 rows.
_NEVER_ANALYSED = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || g from generate_series(1, 10) g",
    "create table k (a int primary key, b text)",
    "insert into k select g, 'v' || g from generate_series(1, 10) g",
]

# Those, and thirty rows of a text column whose lengths vary (RP-386).
# Those, thirty rows of three values, and a B-tree over a third of a
# table's rows each (RP-1124).
_FEW_OUTER_VALUES = _ANALYSED + [
    "create table w (a int, c text)",
    "insert into w select g % 3 - 1, 'x' from generate_series(1, 30) g",
    "create table d (a int, b text)",
    "insert into d select g % 3, 'v' || (g % 10) from generate_series(1, 3000) g",
    "create index d_a on d (a)",
    "analyze w",
    "analyze d",
]

# Those, and a table indexed on two columns (RP-1446).
_COMPOSITE_BESIDE = _ANALYSED + [
    "create table c2 (x int, y int, t text)",
    "insert into c2 select g % 50, g, 'v' || (g % 10) from generate_series(1, 2000) g",
    "create index c2_xy on c2 (x, y)",
    "analyze c2",
]

_ANALYSED_THIRTY = _ANALYSED + [
    "create table s (a int, c text)",
    "insert into s select g, repeat('x', g % 50) from generate_series(1, 30) g",
    "analyze s",
]

# Those, and two rows out of their key's order (RP-978).
_ANALYSED_TWO = _ANALYSED + [
    "create table s2 (a int, c text)",
    "insert into s2 values (2, 'x'), (1, 'y')",
    "analyze s2",
]

# Ten rows, a fifth of their keys NULL, and a thousand (RP-1299, RP-1483).
_FEW_NULL_KEYS = [
    "create table e (a int, b text)",
    "insert into e select case when g % 5 = 0 then null else g end, 'v' || (g % 10)"
    " from generate_series(1, 10) g",
    "create table k (a int primary key, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
    "analyze k",
]

# Ten rows of an indexed key from 2, and a thousand (RP-1480).
_FEW_INDEXED_KEYS = [
    "create table e (a int, b text)",
    "insert into e select g + 1, 'v' || (g % 10) from generate_series(1, 10) g",
    "create index e_a on e (a)",
    "create table k (a int primary key, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
    "analyze k",
]


def _indexed_pair(key: str) -> list[str]:
    """An indexed `e.a` of `key`, `k`, and two rows of `s` out of their
    key's order (RP-1481)."""
    return [
        "create table e (a int, b text)",
        f"insert into e select {key}, 'v' || (g % 10) from generate_series(1, 1000) g",
        "create table k (a int primary key, b text, c int)",
        "insert into k select g, 'v' || (g % 10), g % 20 from generate_series(1, 1000) g",
        "create table s (a int, c text)",
        "insert into s select 3 - g, repeat('x', g % 50) from generate_series(1, 2) g",
        "create index e_a on e (a)",
        "analyze e",
        "analyze k",
        "analyze s",
    ]


# Three analysed tables of 20 and 3,000 rows, one with a second index
# (RP-1059 (3)).
_ANALYSED_TOP_MERGE = [
    "create table p20 (a int primary key, b int, c text)",
    "insert into p20 select g, g % 5, 'c' || (g % 7) from generate_series(1, 20) g",
    "create table h3000 (a int, b int, c text)",
    "insert into h3000 select g, g % 100, 'c' || (g % 13) from generate_series(1, 3000) g",
    "create table i3000 (a int primary key, b int, c text)",
    "create index i3000_b on i3000 (b)",
    "insert into i3000 select g, g % 50, 'c' || (g % 17) from generate_series(1, 3000) g",
    "analyze p20",
    "analyze h3000",
    "analyze i3000",
]

# Tables of 20 to 3,000 rows, with and without a primary key or another
# index, for a chain's merge joins (RP-1059).
_ANALYSED_CHAIN = [
    "create table s30 (a int, b int, c text)",
    "insert into s30 select g, g % 10, 'c' || (g % 7) from generate_series(1, 30) g",
    "analyze s30",
    "create table p20 (a int primary key, b int, c text)",
    "insert into p20 select g, g % 5, 'c' || (g % 7) from generate_series(1, 20) g",
    "analyze p20",
    "create table n300 (a int, b int, c text)",
    "create index n300_a on n300 (a)",
    "insert into n300 select g, g % 60, 'c' || (g % 7) from generate_series(1, 300) g",
    "analyze n300",
    "create table i3000 (a int primary key, b int, c text)",
    "create index i3000_b on i3000 (b)",
    "insert into i3000 select g, g % 50, 'c' || (g % 7) from generate_series(1, 3000) g",
    "analyze i3000",
    "create table k1000 (a int primary key, b int, c text)",
    "insert into k1000 select g, g % 40, 'c' || (g % 7) from generate_series(1, 1000) g",
    "analyze k1000",
]

# Analysed tables of 20 to 3,000 rows, for a chain's nested loops over a
# scan parameterized by the outer row (RP-1059 (2)).
_ANALYSED_PROBED = [
    "create table p20 (a int primary key, b int, c text)",
    "insert into p20 select g, g % 5, 'c' || (g % 7) from generate_series(1, 20) g",
    "analyze p20",
    "create table s30 (a int, b int, c text)",
    "insert into s30 select g, g % 10, 'c' || (g % 7) from generate_series(1, 30) g",
    "analyze s30",
    "create table k1000 (a int primary key, b int, c text)",
    "insert into k1000 select g, g % 40, 'c' || (g % 7) from generate_series(1, 1000) g",
    "analyze k1000",
    "create table h3000 (a int, b int, c text)",
    "insert into h3000 select g, g % 100, 'c' || (g % 13) from generate_series(1, 3000) g",
    "analyze h3000",
    "create table i3000 (a int primary key, b int, c text)",
    "create index i3000_b on i3000 (b)",
    "insert into i3000 select g, g % 50, 'c' || (g % 17) from generate_series(1, 3000) g",
    "analyze i3000",
]

# Those of `_ANALYSED_CHAIN`, never analysed.
_UNANALYSED_CHAIN = [
    f"{s} with (autovacuum_enabled = false)" if s.startswith("create table") else s
    for s in _ANALYSED_CHAIN
    if not s.startswith("analyze")
]

_UNANALYSED_H3000 = [
    "create table h3000 (a int, b int, c text) with (autovacuum_enabled = false)",
    "insert into h3000 select g, g % 100, 'c' || (g % 7) from generate_series(1, 3000) g",
]

# Those, and a text column a quarter NULL (RP-1130).
_ANALYSED_NULLS = _ANALYSED + [
    "create table n (a int, b text)",
    "insert into n select g, case when g % 4 = 0 then null else 'x' end"
    " from generate_series(1, 1000) g",
    "analyze n",
]

# Those, two analysed text columns -- a thousand distinct values and fifty
# of mixed case -- and a table never analysed (RP-404).
_ANALYSED_STRINGS = _ANALYSED + [
    "create table w (a int, c text)",
    "insert into w select g, 'w' || lpad(g::text, 4, '0') from generate_series(1, 1000) g",
    "create table m (a int, c text)",
    "insert into m select g, chr(65 + g % 26) || chr(97 + (g * 7) % 26) || g"
    " from generate_series(1, 50) g",
    "create table zu (a int, c text)",
    "analyze w",
    "analyze m",
]

# Those, and integer columns of other types: unique bigint and smallint,
# and a few repeated values of int and bigint (RP-354).
_ANALYSED_INTS = _ANALYSED + [
    "create table h (a bigint, s smallint)",
    "insert into h select g, g from generate_series(1, 1000) g",
    "create table r (a int)",
    "insert into r select g % 10 from generate_series(1, 1000) g",
    "create table r8 (a bigint, s smallint)",
    "insert into r8 select g % 7, g % 13 from generate_series(1, 1000) g",
    "analyze h",
    "analyze r",
    "analyze r8",
]

# Those, and 500 rows of a double precision column beside an integer one
# (RP-354).
_ANALYSED_FLOAT = _ANALYSED + [
    "create table f (x float8, y int)",
    "insert into f select g, g from generate_series(1, 500) g",
    "analyze f",
]

# Those, and a two-column B-tree whose second column is unique (RP-354).
_ANALYSED_COMPOSITE = _ANALYSED + [
    "create table c2 (x int, y int)",
    "insert into c2 select g % 10, g from generate_series(1, 1000) g",
    "create index c2_xy on c2 (x, y)",
    "analyze c2",
]

# Those, and a column one B-tree leads with and another holds second
# (RP-354).
_ANALYSED_TWO_INDEXES = _ANALYSED + [
    "create table c4 (x int, y int)",
    "insert into c4 select g, (g * 37) % 1000 from generate_series(1, 1000) g",
    "create index c4_xy on c4 (x, y)",
    "create index c4_y on c4 (y)",
    "analyze c4",
]

# Those, a longer primary key, an index of repeated values and a small
# table (RP-1295).
_ANALYSED_ANTI = _ANALYSED + [
    "create table k9 (a int primary key, b text)",
    "insert into k9 select g, 'v' from generate_series(1, 9000) g",
    "create table kx (a int, b text)",
    "insert into kx select g % 100, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create index kx_a on kx (a)",
    "create table sm (a int, b text)",
    "insert into sm select g, 'v' from generate_series(1, 20) g",
    "analyze k9",
    "analyze kx",
    "analyze sm",
]

# Those, twenty and thirty analysed rows, the second's key its primary key,
# and a weakly correlated column under a non-unique index (RP-354).
_ANALYSED_INDEXED_SMALL = _ANALYSED + [
    "create table z (a int, b text)",
    "insert into z select g, 'z' from generate_series(1, 20) g",
    "create table kz (a int primary key, b text)",
    "insert into kz select g, 'k' from generate_series(1, 30) g",
    "create table k2 (x int, y int)",
    "insert into k2 select g, g % 100 from generate_series(1, 1000) g",
    "create index k2_y_idx on k2 (y)",
    "analyze z",
    "analyze kz",
    "analyze k2",
]

# Those, a ten-row table analysed and one never analysed (RP-329).
_ANALYSED_SMALL = _ANALYSED + [
    "create table zs (a int, b text)",
    "insert into zs select g, 'x' from generate_series(1, 10) g",
    "analyze zs",
    "create table zu (a int, b text)",
]

# Two analysed tables joined on b: one whose b is mostly one value (its
# first MCV 0.6), and one whose b is a quarter NULL against seven values
# (RP-330).
# An array column ANALYZE measured: common elements, NULL arrays and NULL
# elements (RP-368).
_UD_ANALYSED = [
    "create table ud (a int[])",
    "insert into ud select array[i % 10, i % 7] from generate_series(1, 1000) i",
    "insert into ud select null from generate_series(1, 100)",
    "insert into ud select array[i, null] from generate_series(1, 50) i",
    "analyze ud",
]
_UD_TEXTS = [
    "create table ud (a text[])",
    "insert into ud select array['x' || (i % 30), 'y' || (i % 3), 'z']"
    " from generate_series(1, 2000) i",
    "analyze ud",
]

_SKEWED = [
    "create table e (a int, b text)",
    "insert into e select g, case when g < 600 then 'x' else 'v' || (g % 50) end"
    " from generate_series(1, 1000) g",
    "analyze e",
    "create table k (a int, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze k",
]
_NULLS = [
    "create table e (a int, b text)",
    "insert into e select g, case when g % 4 = 0 then null else 'v' || (g % 10) end"
    " from generate_series(1, 1000) g",
    "analyze e",
    "create table k (a int, b text)",
    "insert into k select g, 'v' || (g % 7) from generate_series(1, 1000) g",
    "analyze k",
]

# `e.b` nine tenths one value, `k.b` ten, both analysed: PostgreSQL merges
# their LEFT join (RP-366).
_SKEW_MOST = [
    "create table e (a int, b text)",
    "insert into e select g, case when g < 900 then 'x' else 'v' || (g % 50) end"
    " from generate_series(1, 1000) g",
    "analyze e",
    "create table k (a int, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze k",
]

# A table with a defaulted varchar column, analysed (RP-331).
_EC = [
    "create table e (a int, b text, c varchar(10) default 'z')",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
]

# A table with a secondary and a composite index, analysed.
_N = [
    "create table n (a int, b int, c text)",
    "insert into n select g, g % 50, 'x' || (g % 7) from generate_series(1, 5000) g",
    "create index n_b on n (b)",
    "create index n_ab on n (a, b)",
    "analyze n",
]

# 300,000 rows of `(a int, b int)`, 226 a page, and a `work_mem` the
# bitmap of one `b` outgrows (RP-384).
_BIG = [
    "create table big (a int, b int)",
    "insert into big select g, g % 50 from generate_series(1, 300000) g",
    "create index big_b on big (b)",
    "analyze big",
    "set local work_mem = '64kB'",
]

_N10 = [
    "create table n (a int, b int, c text)",
    "insert into n select g, g % 10, 'x' from generate_series(1, 1000) g",
    "create index n_b on n (b)",
    "analyze n",
]

# Tables of 1,000, 1,000 (keyed), 30 and 3,000 rows for the joins whose
# VERBOSE lists follow the plan drawn (RP-966, RP-1059).
_VERBOSE_CHAIN = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
    "create table k (a int primary key, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze k",
    "create table s (a int, b text)",
    "insert into s select g, 'v' || (g % 5) from generate_series(1, 30) g",
    "analyze s",
    "create table h (a int, b text)",
    "insert into h select g, 'v' || (g % 13) from generate_series(1, 3000) g",
    "analyze h",
]

# name: (item, setup, query, PostgreSQL 15.19's rows)
SCENARIOS: dict[str, tuple[str, list[str], str, list[str]]] = {
    # ------------------------------------------- RP-314 a single Seq Scan
    "a table never analysed": (
        "RP-314",
        _E,
        "explain select * from e",
        ["Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)"],
    ),
    "a filter on a table never analysed": (
        "RP-314",
        _E,
        "explain select * from e where a > 3 and b <> 'y'",
        [
            "Seq Scan on e  (cost=0.00..29.05 rows=421 width=36)",
            "  Filter: ((a > 3) AND (b <> 'y'::text))",
        ],
    ),
    "a repeated column": (
        "RP-314",
        _E,
        "explain select a, a from e",
        ["Seq Scan on e  (cost=0.00..22.70 rows=1270 width=8)"],
    ),
    "an analysed table": (
        "RP-314",
        _ANALYSED,
        "explain select * from e where a < 100",
        ["Seq Scan on e  (cost=0.00..17.50 rows=99 width=7)", "  Filter: (a < 100)"],
    ),
    "an analysed table's most common value": (
        "RP-314",
        _ANALYSED,
        "explain select b from e where b = 'v3'",
        ["Seq Scan on e  (cost=0.00..17.50 rows=100 width=3)", "  Filter: (b = 'v3'::text)"],
    ),
    "a catalog's column": (
        "RP-314",
        [],
        "explain select relname from pg_class",
        ["Seq Scan on pg_class  (cost=0.00..18.10 rows=410 width=64)"],
    ),
    "a catalog's histogram": (
        "RP-314",
        [],
        "explain select * from pg_attribute where attnum > 0",
        [
            "Seq Scan on pg_attribute  (cost=0.00..94.18 rows=2406 width=240)",
            "  Filter: (attnum > 0)",
        ],
    ),
    "a catalog in JSON": (
        "RP-314",
        [],
        "explain (format json) select * from pg_namespace",
        [
            '[\n  {\n    "Plan": {\n      "Node Type": "Seq Scan",\n'
            '      "Parallel Aware": false,\n      "Async Capable": false,\n'
            '      "Relation Name": "pg_namespace",\n      "Alias": "pg_namespace",\n'
            '      "Startup Cost": 0.00,\n      "Total Cost": 1.04,\n'
            '      "Plan Rows": 4,\n      "Plan Width": 117\n    }\n  }\n]'
        ],
    ),
    "a catalog's size in pg_class": (
        "RP-314",
        [],
        "select relpages::text || ' ' || reltuples::text || ' ' || relallvisible::text"
        " from pg_class where relname = 'pg_type'",
        ["15 611 15"],
    ),
    # ----------------------------------- each other node kind, its own item
    "index scan": (
        "RP-317",
        _ANALYSED,
        "explain select * from k where a = 5",
        [
            "Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "  Index Cond: (a = 5)",
        ],
    ),
    "an index scan's output column": (
        "RP-317",
        _ANALYSED,
        "explain select b from k where a = 500",
        [
            "Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=3)",
            "  Index Cond: (a = 500)",
        ],
    ),
    "sort": (
        "RP-318",
        _ANALYSED,
        "explain select * from e order by b",
        [
            "Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "  Sort Key: b",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a sort past work_mem": (
        "RP-318",
        [
            "set local work_mem = '64kB'",
            "create table s (a int, b text)",
            "insert into s select g, 'v' || (g % 10) from generate_series(1, 5000) g",
            "analyze s",
        ],
        "explain select * from s order by b desc",
        [
            "Sort  (cost=450.19..462.69 rows=5000 width=7)",
            "  Sort Key: b DESC",
            "  ->  Seq Scan on s  (cost=0.00..73.00 rows=5000 width=7)",
        ],
    ),
    "limit": (
        "RP-319",
        _ANALYSED,
        "explain select * from e limit 5",
        [
            "Limit  (cost=0.00..0.07 rows=5 width=7)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "limit with an offset and a filter": (
        "RP-319",
        _ANALYSED,
        "explain select * from e where a < 500 offset 100 limit 5",
        [
            "Limit  (cost=3.51..3.68 rows=5 width=7)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=499 width=7)",
            "        Filter: (a < 500)",
        ],
    ),
    "limit 0": (
        "RP-319",
        _ANALYSED,
        "explain select a from e limit 0",
        [
            "Limit  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "an offset alone": (
        "RP-319",
        _ANALYSED,
        "explain select * from e offset 990",
        [
            "Limit  (cost=14.85..15.00 rows=10 width=7)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "unique": (
        "RP-320",
        _ANALYSED,
        "explain select distinct a from e order by a",
        [
            "Unique  (cost=64.83..69.83 rows=1000 width=4)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=4)",
            "        Sort Key: a",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "aggregate": (
        "RP-321",
        _ANALYSED,
        "explain select count(*) from e",
        [
            "Aggregate  (cost=17.50..17.51 rows=1 width=8)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=0)",
        ],
    ),
    "a count of a column under a filter": (
        "RP-321",
        _ANALYSED,
        "explain select count(a) from e where a < 500",
        [
            "Aggregate  (cost=18.75..18.76 rows=1 width=8)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=499 width=4)",
            "        Filter: (a < 500)",
        ],
    ),
    "two counts": (
        "RP-321",
        _ANALYSED,
        "explain select count(*), count(b) from e",
        [
            "Aggregate  (cost=20.00..20.01 rows=1 width=16)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    "hashaggregate": (
        "RP-322",
        _ANALYSED,
        "explain select b, count(*) from e group by b",
        [
            "HashAggregate  (cost=20.00..20.10 rows=10 width=11)",
            "  Group Key: b",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    "a grouped count of a column under a filter": (
        "RP-322",
        _ANALYSED,
        "explain select count(a), b from e where a < 500 group by b",
        [
            "HashAggregate  (cost=19.99..20.09 rows=10 width=11)",
            "  Group Key: b",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=499 width=7)",
            "        Filter: (a < 500)",
        ],
    ),
    "a group with two counts": (
        "RP-322",
        _ANALYSED,
        "explain select b, count(*), count(a) from e group by b",
        [
            "HashAggregate  (cost=22.50..22.60 rows=10 width=19)",
            "  Group Key: b",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "windowagg": (
        "RP-323",
        _ANALYSED,
        "explain select a, row_number() over () from e",
        [
            "WindowAgg  (cost=0.00..27.50 rows=1000 width=12)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "two ranking functions alone": (
        "RP-323",
        _ANALYSED,
        "explain select row_number() over (), rank() over () from e",
        [
            "WindowAgg  (cost=0.00..30.00 rows=1000 width=16)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=0)",
        ],
    ),
    "a windowagg over a sort": (
        "RP-347",
        _ANALYSED,
        "explain select a, row_number() over (order by a) from e",
        [
            "WindowAgg  (cost=64.83..82.33 rows=1000 width=12)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=4)",
            "        Sort Key: a",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a partitioned windowagg over a sort": (
        "RP-347",
        _ANALYSED,
        "explain select a, b, rank() over (partition by b order by a desc) from e",
        [
            "WindowAgg  (cost=64.83..84.83 rows=1000 width=15)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: b, a DESC",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a window ordered nulls first": (
        "RP-347",
        _ANALYSED,
        "explain select row_number() over (order by a nulls first) from e",
        [
            "WindowAgg  (cost=64.83..82.33 rows=1000 width=12)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=4)",
            "        Sort Key: a NULLS FIRST",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "an aggregate over a window": (
        "RP-351",
        _ANALYSED,
        "explain select a, sum(a) over () from e",
        [
            "WindowAgg  (cost=0.00..27.50 rows=1000 width=12)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a window function with an argument": (
        "RP-351",
        _ANALYSED,
        "explain select a, lag(a) over (order by a) from e",
        [
            "WindowAgg  (cost=64.83..82.33 rows=1000 width=8)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=4)",
            "        Sort Key: a",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a count of a column a window reads": (
        "RP-351",
        _ANALYSED,
        "explain select a, count(b) over () from e",
        [
            "WindowAgg  (cost=0.00..27.50 rows=1000 width=12)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an aggregate with a constant argument": (
        "RP-351",
        _ANALYSED,
        "explain select a, string_agg(b, ',') over () from e",
        [
            "WindowAgg  (cost=0.00..27.50 rows=1000 width=36)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an aggregate under a filter clause": (
        "RP-352",
        _ANALYSED,
        "explain select a, sum(a) filter (where a > 5) over () from e",
        [
            "WindowAgg  (cost=0.00..30.00 rows=1000 width=12)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "an aggregate of an expression": (
        "RP-352",
        _ANALYSED,
        "explain select a, sum(a+1) over () from e",
        [
            "WindowAgg  (cost=0.00..30.00 rows=1000 width=12)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "two windows stacked": (
        "RP-355",
        _ANALYSED,
        "explain select a, row_number() over (order by a), rank() over (order by b) from e",
        [
            "WindowAgg  (cost=132.16..149.66 rows=1000 width=23)",
            "  ->  Sort  (cost=132.16..134.66 rows=1000 width=15)",
            "        Sort Key: a",
            "        ->  WindowAgg  (cost=64.83..82.33 rows=1000 width=15)",
            "              ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "                    Sort Key: b",
            "                    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a fresh private PostgreSQL 15.19 cluster (RP-355): the
    # window with the higher first key ref goes below, a window whose keys
    # prefix the order below needs no Sort, and functions over one window
    # share its WindowAgg.
    "two windows stacked, later key first": (
        "RP-355",
        _ANALYSED,
        "explain select a, rank() over (order by b), row_number() over (order by a) from e",
        [
            "WindowAgg  (cost=132.16..149.66 rows=1000 width=23)",
            "  ->  Sort  (cost=132.16..134.66 rows=1000 width=15)",
            "        Sort Key: b",
            "        ->  WindowAgg  (cost=64.83..82.33 rows=1000 width=15)",
            "              ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "                    Sort Key: a",
            "                    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "two windows stacked on one sort": (
        "RP-355",
        _ANALYSED,
        "explain select a, row_number() over (order by a),"
        " rank() over (partition by a order by b) from e",
        [
            "WindowAgg  (cost=64.83..99.83 rows=1000 width=23)",
            "  ->  WindowAgg  (cost=64.83..84.83 rows=1000 width=15)",
            "        ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "              Sort Key: a, b",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an empty window over a shared one": (
        "RP-355",
        _ANALYSED,
        "explain select a, row_number() over (), rank() over (order by b),"
        " dense_rank() over (order by b) from e",
        [
            "WindowAgg  (cost=64.83..97.33 rows=1000 width=31)",
            "  ->  WindowAgg  (cost=64.83..84.83 rows=1000 width=23)",
            "        ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "              Sort Key: b",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a ranking function under a filter": (
        "RP-323",
        _ANALYSED,
        "explain select b, dense_rank() over () from e where a < 500",
        [
            "WindowAgg  (cost=0.00..23.74 rows=499 width=11)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=499 width=3)",
            "        Filter: (a < 500)",
        ],
    ),
    "append": (
        "RP-324",
        _ANALYSED,
        "explain select a from e union all select a from k",
        [
            "Append  (cost=0.00..40.00 rows=2000 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "an append of a filtered text column": (
        "RP-346",
        _ANALYSED,
        "explain select a, b from e where a < 100 union all select a, b from k",
        [
            "Append  (cost=0.00..38.98 rows=1099 width=7)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=99 width=7)",
            "        Filter: (a < 100)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "result": (
        "RP-325",
        [],
        "explain select 1",
        ["Result  (cost=0.00..0.01 rows=1 width=4)"],
    ),
    "a result's widths": (
        "RP-325",
        [],
        "explain select 1, 'abc'::text, 2.5, 1::int8, true",
        ["Result  (cost=0.00..0.01 rows=1 width=77)"],
    ),
    "a result's untyped literal and null": (
        "RP-325",
        [],
        "explain select 'x', null",
        ["Result  (cost=0.00..0.01 rows=1 width=64)"],
    ),
    "a result of a bounded varchar": (
        "RP-325",
        [],
        "explain select 'ab'::varchar(10)",
        ["Result  (cost=0.00..0.01 rows=1 width=38)"],
    ),
    "values scan": (
        "RP-326",
        [],
        "explain values (1), (2)",
        ['Values Scan on "*VALUES*"  (cost=0.00..0.03 rows=2 width=4)'],
    ),
    "a values scan of modified and common types": (
        "RP-326",
        [],
        "explain values ('a'::varchar(10), 1.5), ('bb'::varchar(10), 2)",
        ['Values Scan on "*VALUES*"  (cost=0.00..0.03 rows=2 width=70)'],
    ),
    "a values scan whose typmods differ": (
        "RP-326",
        [],
        "explain values ('a'::varchar(10)), ('bb'), ('c')",
        ['Values Scan on "*VALUES*"  (cost=0.00..0.04 rows=3 width=32)'],
    ),
    "function scan": (
        "RP-327",
        [],
        "explain select * from generate_series(1, 10)",
        ["Function Scan on generate_series  (cost=0.00..0.10 rows=10 width=4)"],
    ),
    "a bigint function scan": (
        "RP-327",
        [],
        "explain select * from generate_series(1::int8, 300)",
        ["Function Scan on generate_series  (cost=0.00..3.00 rows=300 width=8)"],
    ),
    "an empty function scan": (
        "RP-327",
        [],
        "explain select * from generate_series(5, 1)",
        ["Function Scan on generate_series  (cost=0.00..0.01 rows=1 width=4)"],
    ),
    "a function scan with a step": (
        "RP-327",
        [],
        "explain select generate_series from generate_series(10, 1, -2)",
        ["Function Scan on generate_series  (cost=0.00..0.05 rows=5 width=4)"],
    ),
    "subquery scan": (
        "RP-328",
        _ANALYSED,
        "explain select * from (select a from e limit 3) s where a > 1",
        [
            "Subquery Scan on s  (cost=0.00..0.08 rows=2 width=4)",
            "  Filter: (s.a > 1)",
            "  ->  Limit  (cost=0.00..0.04 rows=3 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "subquery scan of two clauses": (
        "RP-328",
        _ANALYSED,
        "explain select a from (select a, b from e limit 100) s where a < 3 and b <> 'x'",
        [
            "Subquery Scan on s  (cost=0.00..3.00 rows=1 width=4)",
            "  Filter: ((s.a < 3) AND (s.b <> 'x'::text))",
            "  ->  Limit  (cost=0.00..1.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "subquery scan over an offset": (
        "RP-328",
        _ANALYSED,
        "explain select * from (select a from e limit 10 offset 5) s where a = 7",
        [
            "Subquery Scan on s  (cost=0.07..0.35 rows=1 width=4)",
            "  Filter: (s.a = 7)",
            "  ->  Limit  (cost=0.07..0.22 rows=10 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "subquery scan of a renamed column": (
        "RP-328",
        _ANALYSED,
        "explain select x from (select a as x from e limit 50) s where x > 10",
        [
            "Subquery Scan on s  (cost=0.00..1.38 rows=50 width=4)",
            "  Filter: (s.x > 10)",
            "  ->  Limit  (cost=0.00..0.75 rows=50 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "subquery scan of a table never analysed": (
        "RP-328",
        _E,
        "explain select * from (select a, b from e limit 100) s where a > 500",
        [
            "Subquery Scan on s  (cost=0.00..3.04 rows=33 width=36)",
            "  Filter: (s.a > 500)",
            "  ->  Limit  (cost=0.00..1.79 rows=100 width=36)",
            "        ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # ------------------------------------- RP-348 a Filter's text and order
    "an IN list's filter": (
        "RP-348",
        _ANALYSED,
        "explain select * from e where a in (1, 2, 3)",
        [
            "Seq Scan on e  (cost=0.00..18.75 rows=3 width=7)",
            "  Filter: (a = ANY ('{1,2,3}'::integer[]))",
        ],
    ),
    "a filter's clauses in cost order": (
        "RP-348",
        _E,
        "explain select * from e where a = 5 and b > 'q'",
        [
            "Seq Scan on e  (cost=0.00..29.05 rows=2 width=36)",
            "  Filter: ((b > 'q'::text) AND (a = 5))",
        ],
    ),
    "a text range on an analysed table": (
        "RP-348",
        _ANALYSED,
        "explain select * from e where b > 'q'",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=1000 width=7)",
            "  Filter: (b > 'q'::text)",
        ],
    ),
    "an IN list of strings array_out quotes": (
        "RP-348",
        _ANALYSED,
        "explain select * from e where b in ('x', 'a b', '', 'NULL', 'it''s', 'q\"r')",
        [
            "Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            '  Filter: (b = ANY (\'{x,"a b","","NULL",it\'\'s,"q\\"r"}\'::text[]))',
        ],
    ),
    "a null test, a range and an equality in cost order": (
        "RP-348",
        _ANALYSED,
        "explain select * from e where b is null and a = 3 and b < 'z'",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((b IS NULL) AND (b < 'z'::text) AND (a = 3))",
        ],
    ),
    "a subquery scan's filter in cost order": (
        "RP-348",
        _ANALYSED,
        "explain select * from (select a, b from e limit 50) s where a = 5 and b > 'q'",
        [
            "Subquery Scan on s  (cost=0.00..1.50 rows=1 width=7)",
            "  Filter: ((s.b > 'q'::text) AND (s.a = 5))",
            "  ->  Limit  (cost=0.00..0.75 rows=50 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # ----------------------------- RP-349 an IN list's NULL element's cost (fixed)
    "an IN list with a NULL": (
        "RP-349",
        _ANALYSED,
        "explain select * from e where a in (1, null, 3)",
        [
            "Seq Scan on e  (cost=0.00..18.75 rows=2 width=7)",
            "  Filter: (a = ANY ('{1,NULL,3}'::integer[]))",
        ],
    ),
    # ----------------------------- RP-367 an array operator's filter
    "an array containment": (
        "RP-367",
        ["create table ud (a int[])"],
        "explain select * from ud where a @> '{1}'",
        [
            "Seq Scan on ud  (cost=0.00..27.00 rows=7 width=32)",
            "  Filter: (a @> '{1}'::integer[])",
        ],
    ),
    "an array overlap of two elements": (
        "RP-367",
        ["create table ud (a int[])"],
        "explain select * from ud where a && '{1,2}'",
        [
            "Seq Scan on ud  (cost=0.00..27.00 rows=14 width=32)",
            "  Filter: (a && '{1,2}'::integer[])",
        ],
    ),
    "an array contained by a constant": (
        "RP-367",
        ["create table ud (a int[])"],
        "explain select * from ud where a <@ '{1,2}'",
        [
            "Seq Scan on ud  (cost=0.00..27.00 rows=7 width=32)",
            "  Filter: (a <@ '{1,2}'::integer[])",
        ],
    ),
    "an array containing a repeated element": (
        "RP-367",
        ["create table ud (a int[])"],
        "explain select * from ud where a @> '{1,2,2}'",
        [
            "Seq Scan on ud  (cost=0.00..27.00 rows=1 width=32)",
            "  Filter: (a @> '{1,2,2}'::integer[])",
        ],
    ),
    "an array containing a NULL": (
        "RP-367",
        ["create table ud (a int[])"],
        "explain select * from ud where a @> '{1,NULL}'",
        [
            "Seq Scan on ud  (cost=0.00..27.00 rows=1 width=32)",
            "  Filter: (a @> '{1,NULL}'::integer[])",
        ],
    ),
    "two array operators": (
        "RP-367",
        ["create table ud (a int[])"],
        "explain select * from ud where a @> '{1}' and a && '{3}'",
        [
            "Seq Scan on ud  (cost=0.00..30.40 rows=1 width=32)",
            "  Filter: ((a @> '{1}'::integer[]) AND (a && '{3}'::integer[]))",
        ],
    ),
    "a constant contained by an array": (
        "RP-367",
        ["create table ud (a int[])"],
        "explain select * from ud where '{1}' <@ a",
        [
            "Seq Scan on ud  (cost=0.00..27.00 rows=7 width=32)",
            "  Filter: ('{1}'::integer[] <@ a)",
        ],
    ),
    "a constant equal to ANY of an array column": (
        "RP-368",
        ["create table ud (a int[])"],
        "explain select * from ud where 1 = any(a)",
        [
            "Seq Scan on ud  (cost=0.00..40.60 rows=7 width=32)",
            "  Filter: (1 = ANY (a))",
        ],
    ),
    "an analysed array containment": (
        "RP-368",
        [
            "create table ud (a int[])",
            "insert into ud select array[i % 10, i % 7] from generate_series(1, 1000) i",
            "analyze ud",
        ],
        "explain select * from ud where a @> '{1}'",
        [
            "Seq Scan on ud  (cost=0.00..20.50 rows=228 width=29)",
            "  Filter: (a @> '{1}'::integer[])",
        ],
    ),
    "a constant unequal to ALL of an array column": (
        "RP-368",
        ["create table ud (a int[])"],
        "explain select * from ud where 1 <> all(a)",
        ["Seq Scan on ud  (cost=0.00..40.60 rows=1353 width=32)", "  Filter: (1 <> ALL (a))"],
    ),
    "a constant less than ANY of an array column": (
        "RP-368",
        ["create table ud (a int[])"],
        "explain select * from ud where 1 < any(a)",
        ["Seq Scan on ud  (cost=0.00..40.60 rows=1336 width=32)", "  Filter: (1 < ANY (a))"],
    ),
    "a cross-type constant equal to ANY of an array column": (
        "RP-370",
        ["create table ud (a int[])"],
        "explain select * from ud where 1::bigint = any(a)",
        [
            "Seq Scan on ud  (cost=0.00..40.60 rows=66 width=32)",
            "  Filter: ('1'::bigint = ANY (a))",
        ],
    ),
    "a constant equal to ANY of an analysed array column": (
        "RP-368",
        _UD_ANALYSED,
        "explain select * from ud where 1 = any(a)",
        ["Seq Scan on ud  (cost=0.00..34.88 rows=229 width=29)", "  Filter: (1 = ANY (a))"],
    ),
    "a constant equal to ALL of an analysed array column": (
        "RP-368",
        _UD_ANALYSED,
        "explain select * from ud where 1 = all(a)",
        ["Seq Scan on ud  (cost=0.00..34.88 rows=18 width=29)", "  Filter: (1 = ALL (a))"],
    ),
    "a constant unequal to ANY of an analysed array column": (
        "RP-368",
        _UD_ANALYSED,
        "explain select * from ud where 1 <> any(a)",
        ["Seq Scan on ud  (cost=0.00..34.88 rows=1132 width=29)", "  Filter: (1 <> ANY (a))"],
    ),
    "an analysed array overlap": (
        "RP-368",
        _UD_ANALYSED,
        "explain select * from ud where a && '{1,99}'",
        [
            "Seq Scan on ud  (cost=0.00..23.38 rows=229 width=29)",
            "  Filter: (a && '{1,99}'::integer[])",
        ],
    ),
    "an analysed array contained by a constant": (
        "RP-368",
        _UD_ANALYSED,
        "explain select * from ud where a <@ '{1,2,3}'",
        [
            "Seq Scan on ud  (cost=0.00..23.38 rows=137 width=29)",
            "  Filter: (a <@ '{1,2,3}'::integer[])",
        ],
    ),
    "an analysed array contained by every common element": (
        "RP-368",
        _UD_ANALYSED,
        "explain select * from ud where a <@ '{0,1,2,3,4,5,6,7,8,9}'",
        [
            "Seq Scan on ud  (cost=0.00..23.38 rows=965 width=29)",
            "  Filter: (a <@ '{0,1,2,3,4,5,6,7,8,9}'::integer[])",
        ],
    ),
    "an analysed text array containment": (
        "RP-368",
        _UD_TEXTS,
        "explain select * from ud where a @> '{x1,y2}'",
        [
            "Seq Scan on ud  (cost=0.00..44.00 rows=22 width=45)",
            "  Filter: (a @> '{x1,y2}'::text[])",
        ],
    ),
    "an analysed text array contained by a constant": (
        "RP-368",
        _UD_TEXTS,
        "explain select * from ud where a <@ '{x1,y1,y2,z}'",
        [
            "Seq Scan on ud  (cost=0.00..44.00 rows=202 width=45)",
            "  Filter: (a <@ '{x1,y1,y2,z}'::text[])",
        ],
    ),
    # ----------------------------- RP-350 a column equal to two constants
    "a column equal to two constants": (
        "RP-350",
        _ANALYSED,
        "explain select * from e where a = 1 and a = 2",
        [
            "Result  (cost=0.00..17.50 rows=1 width=7)",
            "  One-Time Filter: false",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 1)",
        ],
    ),
    "a column equal to three constants": (
        "RP-350",
        _ANALYSED,
        "explain select * from e where a = 2 and a = 1 and a = 2 and a = 3",
        [
            "Result  (cost=0.00..17.50 rows=1 width=7)",
            "  One-Time Filter: (false AND false)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 2)",
        ],
    ),
    "two classes each equal to two constants": (
        "RP-350",
        _ANALYSED,
        "explain select * from e where a = 1 and b = 'v1' and a = 2 and a > 0 and b = 'v2'",
        [
            "Result  (cost=0.00..22.50 rows=1 width=7)",
            "  One-Time Filter: (false AND false)",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "        Filter: ((a > 0) AND (a = 1) AND (b = 'v1'::text))",
        ],
    ),
    "a repeated equality is one clause": (
        "RP-350",
        _ANALYSED,
        "explain select * from e where a = 1 and b = 'v1' and 1 = a",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((a = 1) AND (b = 'v1'::text))",
        ],
    ),
    "a gated scan under a sort": (
        "RP-350",
        _ANALYSED,
        "explain select * from e where a = 1 and a = 2 order by b",
        [
            "Sort  (cost=17.51..17.52 rows=1 width=7)",
            "  Sort Key: b",
            "  ->  Result  (cost=0.00..17.50 rows=1 width=7)",
            "        One-Time Filter: false",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 1)",
        ],
    ),
    "nested loop": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, e e2 where e.a < e2.a",
        [
            "Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "nested loop, the smaller side materialised": (
        "RP-329",
        _ANALYSED_SMALL,
        "explain select * from zs, e where e.a < zs.a",
        [
            "Nested Loop  (cost=0.00..166.12 rows=3333 width=13)",
            "  Join Filter: (e.a < zs.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..1.15 rows=10 width=6)",
            "        ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=6)",
        ],
    ),
    "nested loop, a cross join": (
        "RP-329",
        _ANALYSED_SMALL,
        "explain select * from e, zu",
        [
            "Nested Loop  (cost=0.00..15915.20 rows=1270000 width=43)",
            "  ->  Seq Scan on zu  (cost=0.00..22.70 rows=1270 width=36)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "nested loop, the columns it reads": (
        "RP-329",
        _ANALYSED,
        "explain select e.a from e, e e2 where e.a < e2.a",
        [
            "Nested Loop  (cost=0.00..15032.50 rows=333333 width=4)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "nested loop, a filtered side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, e e2 where e.a < e2.a and e.a > 5",
        [
            "Nested Loop  (cost=0.00..14959.99 rows=331667 width=14)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..22.48 rows=995 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=995 width=7)",
            "              Filter: (a > 5)",
        ],
    ),
    # ------------------- RP-354 the nested loops RP-329 leaves at zeros
    # Split from RP-354 and fixed: an inequality between the sides is the
    # indexed side's parameterized Index Cond (`DEFAULT_INEQ_SEL` a scan,
    # `loop_count` the outer rows), written inner column first.
    "nested loop into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, k where e.a < k.a",
        [
            "Nested Loop  (cost=0.28..9487.50 rows=333333 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    # Split from RP-354 and fixed: the other join clauses move into the
    # parameterized scan as its Filter (`join_clause_is_movable_into`), and
    # cut its rows.
    "nested loop into an index with a moved filter": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, k where k.a >= e.a and e.b <> k.b",
        [
            "Nested Loop  (cost=0.28..9990.00 rows=300000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=300 width=7)",
            "        Index Cond: (a >= e.a)",
            "        Filter: (e.b <> b)",
        ],
    ),
    # Split from RP-354 and fixed: a LEFT join's nullable side is read
    # through its index too, its ON's other clause the scan's Filter.
    "nested loop left join into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.b <> k.b",
        [
            "Nested Loop Left Join  (cost=0.28..9990.00 rows=300000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=300 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (e.b <> b)",
        ],
    ),
    # Split from RP-354 and fixed: a `<>` the Index Cond implies is costed
    # but not printed (`create_indexscan_plan`'s `predicate_implied_by`).
    "nested loop into an index with an implied filter": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, k where e.a > k.a and e.a <> k.a and e.b <> k.b",
        [
            "Nested Loop  (cost=0.28..10822.50 rows=299700 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..7.81 rows=300 width=7)",
            "        Index Cond: (a < e.a)",
            "        Filter: (e.b <> b)",
        ],
    ),
    # Split from RP-354 and fixed: the index holds every column read, an
    # Index Only Scan, its heap fetches cut by the all-visible fraction
    # (none here: the table was never vacuumed).
    "nested loop into an index-only scan": (
        "RP-329",
        _ANALYSED,
        "explain select k.a from e, k where e.a < k.a",
        [
            "Nested Loop  (cost=0.28..9487.50 rows=333333 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=4)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    # Split from RP-354 and fixed: a JOIN ... ON's conjuncts are the join's
    # clauses, and a `<>` cannot be an indexed side's Index Cond, so an
    # indexed table's plain Seq Scan is the inner PostgreSQL weighs.
    "nested loop on an ON's inequality": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join k on e.a <> k.a",
        [
            "Nested Loop  (cost=0.00..15032.50 rows=999000 width=14)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a `<>` conjunct is `neqjoinsel`, one
    # minus `eqjoinsel_inner` over the two columns' MCV lists.
    "nested loop with a not-equal filter": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, e e2 where e.a < e2.a and e.b <> e2.b",
        [
            "Nested Loop  (cost=0.00..17532.50 rows=300000 width=14)",
            "  Join Filter: ((e.a < e2.a) AND (e.b <> e2.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a LEFT join's nested loop keeps its
    # nullable side inner, and its rows are never fewer than the outer's.
    "nested loop left join": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a < e2.a",
        [
            "Nested Loop Left Join  (cost=0.00..15032.50 rows=333333 width=14)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a LEFT join's ON conjunct over its
    # outer side alone stays a join filter, estimated from that column's
    # statistics, a single bound among the range clauses.
    "nested loop left join with a one-sided ON conjunct": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a > 990",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=9990 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a > 990))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Its two bounds on one column are one range (`addRangeClause`).
    "nested loop left join with two one-sided bounds": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a > 990 and e.a < 995",
        [
            "Nested Loop Left Join  (cost=0.00..20032.50 rows=3996 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a > 990) AND (e.a < 995))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # An equality with a constant, from the column's MCV list.
    "nested loop left join with a one-sided equality": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.b = 'v3'",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=99900 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.b = 'v3'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The outer side a primary key's table, its column stored as `_id`.
    "nested loop left join with a one-sided ON conjunct on a primary key": (
        "RP-329",
        _ANALYSED,
        "explain select * from k left join e on k.a <> e.a and k.a > 990",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=9990 width=14)",
            "  Join Filter: ((k.a <> e.a) AND (k.a > 990))",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: the inner read through its index
    # parameterized by the outer row, the outer restriction -- which no
    # inner scan can take (`join_clause_is_movable_into`) -- the join's
    # only filter.
    "nested loop left join with a one-sided ON conjunct into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a > 990",
        [
            "Nested Loop Left Join  (cost=0.28..10320.00 rows=3333 width=14)",
            "  Join Filter: (e.a > 990)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    # Two restrictions of the outer side, both kept at the join.
    "nested loop left join with two one-sided ON conjuncts into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a > 990 and e.b = 'v1'",
        [
            "Nested Loop Left Join  (cost=0.28..11152.50 rows=1000 width=14)",
            "  Join Filter: ((e.a > 990) AND (e.b = 'v1'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    # A literal that reads like the inner's column is still the outer's.
    "nested loop left join with a one-sided ON literal naming the inner": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.b <> 'k.a'",
        [
            "Nested Loop Left Join  (cost=0.28..10320.00 rows=333333 width=14)",
            "  Join Filter: (e.b <> 'k.a'::text)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    # The inner index-only, the outer restriction still the join's.
    "nested loop left join with a one-sided ON conjunct into an index only scan": (
        "RP-329",
        _ANALYSED,
        "explain select e.a, k.a from e left join k on e.a < k.a and e.a > 990",
        [
            "Nested Loop Left Join  (cost=0.28..10320.00 rows=3333 width=8)",
            "  Join Filter: (e.a > 990)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=4)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    # Split from RP-354 and fixed: an inner clause over a cast of the
    # inner's column is the parameterized scan's Filter, costed with the
    # cast (text to int is a CoerceViaIO, two calls), the cast an
    # expression with no statistics (`var_eq_non_const`'s 1/200).
    "nested loop left join with a cast clause into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a <> k.b::int",
        [
            "Nested Loop Left Join  (cost=0.28..11975.00 rows=333000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.64 rows=332 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (e.a <> (b)::integer)",
        ],
    ),
    # The same over an inner join.
    "nested loop with a cast clause into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join k on e.a < k.a and e.a <> k.b::int",
        [
            "Nested Loop  (cost=0.28..11975.00 rows=333000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.64 rows=332 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (e.a <> (b)::integer)",
        ],
    ),
    # The outer's column cast: the inner's own column keeps its
    # statistics (`var_eq_non_const` over k.b), the join's `eqjoinsel`
    # takes the cast's default 200 distinct values.
    "nested loop left join with a cast of the outer's column into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a::text <> k.b",
        [
            "Nested Loop Left Join  (cost=0.28..11655.00 rows=331667 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.64 rows=300 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: ((e.a)::text <> b)",
        ],
    ),
    # A cast in a Join Filter over two sequential scans costs its calls
    # on every pair; before, a cast was priced as nothing.
    "nested loop left join with a cast in its join filter": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.b::int",
        [
            "Nested Loop Left Join  (cost=0.00..20032.50 rows=999000 width=14)",
            "  Join Filter: (e.a <> (e2.b)::integer)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "nested loop left join with a cast in an inequality": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a < e2.b::int",
        [
            "Nested Loop Left Join  (cost=0.00..20032.50 rows=333333 width=14)",
            "  Join Filter: (e.a < (e2.b)::integer)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "comma join with a cast in an inequality": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, e e2 where e.a < e2.b::int",
        [
            "Nested Loop  (cost=0.00..20032.50 rows=333333 width=14)",
            "  Join Filter: (e.a < (e2.b)::integer)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Still open: a function call in a join filter costs its `procost` a
    # pair; here it is priced as nothing.
    "nested loop left join with a function call in its join filter": (
        "RP-910:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a < abs(e2.a)",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=333333 width=14)",
            "  Join Filter: (e.a < abs(e2.a))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: PostgreSQL's arm64 build fuses each
    # `cost += a * b` into one multiply-add, which puts the .525 total a
    # ULP above the tie; summed unfused it printed a cent under.
    "nested loop left join of two index scans with a one-sided ON conjunct": (
        "RP-329",
        _ANALYSED,
        "explain select * from k left join k k2 on k.a < k2.a and k.a > 990 where k.a > 900",
        [
            "Nested Loop Left Join  (cost=0.55..1076.53 rows=333 width=14)",
            "  Join Filter: (k.a > 990)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..10.03 rows=100 width=7)",
            "        Index Cond: (a > 900)",
            "  ->  Index Scan using k_pkey on k k2  (cost=0.28..6.50 rows=333 width=7)",
            "        Index Cond: (a > k.a)",
        ],
    ),
    # Split from RP-354 and fixed: two bounds on the index column are one
    # Index Cond of both, each `DEFAULT_INEQ_SEL` (a join clause never
    # pairs into a range); before, the nested loop printed zeros.
    "nested loop left join into an index bounded on both sides": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a > k.a",
        [
            "Nested Loop Left Join  (cost=0.28..3660.00 rows=111111 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..2.53 rows=111 width=7)",
            "        Index Cond: ((a > e.a) AND (a < e.a))",
        ],
    ),
    "nested loop into an index bounded on both sides, analysed": (
        "RP-329",
        _ANALYSED,
        "explain (analyze, timing off, summary off)"
        " select * from e join k on e.a <= k.a and e.a >= k.a",
        [
            "Nested Loop  (cost=0.28..3660.00 rows=111111 width=14) (actual rows=1000 loops=1)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7) (actual rows=1000 loops=1)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..2.53 rows=111 width=7)"
            " (actual rows=1 loops=1000)",
            "        Index Cond: ((a >= e.a) AND (a <= e.a))",
        ],
    ),
    "nested loop left join into an index bounded on both sides with a filter": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a > k.a and e.b <> k.b",
        [
            "Nested Loop Left Join  (cost=0.28..3827.50 rows=100000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..2.81 rows=100 width=7)",
            "        Index Cond: ((a > e.a) AND (a < e.a))",
            "        Filter: (e.b <> b)",
        ],
    ),
    # Split from RP-354 and fixed: an inequality whose operands are no
    # bare key of the indexed side matches no column index, so it stays
    # the Join Filter over that side's plain scan; before, any inequality
    # not between two bare keys left an indexed join at zeros.
    "nested loop left join on an expression of the inner side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a + 1",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=333333 width=14)",
            "  Join Filter: (e.a < (k.a + 1))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "nested loop left join on expressions of both sides": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a + 1 < k.a + 1",
        [
            "Nested Loop Left Join  (cost=0.00..20032.50 rows=333333 width=14)",
            "  Join Filter: ((e.a + 1) < (k.a + 1))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The indexed table preserved: an outer side is never parameterized.
    "nested loop left join from an indexed side on an expression": (
        "RP-329",
        _ANALYSED,
        "explain select * from k left join k k2 on k.a < k2.a + 1",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=333333 width=14)",
            "  Join Filter: (k.a < (k2.a + 1))",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k k2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "comma join on an expression of an indexed side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, k where e.a < k.a + 1",
        [
            "Nested Loop  (cost=0.00..17532.50 rows=333333 width=14)",
            "  Join Filter: (e.a < (k.a + 1))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Beside a key-to-key bound, the expression clause moves into the
    # parameterized scan as its Filter.
    "nested loop left join into an index with an expression filter": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a > k.a - 5",
        [
            "Nested Loop Left Join  (cost=0.28..8932.50 rows=111111 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..7.81 rows=111 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (e.a > (a - 5))",
        ],
    ),
    # Split from RP-354 and fixed: an expression of the outer side against
    # the inner's bare key is the inner index's parameterized Index Cond,
    # its operators evaluated once a scan (`qual_arg_cost`); before, the
    # join printed zeros.
    "nested loop left join into an index on an expression of the outer side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a + 1 < k.a",
        [
            "Nested Loop Left Join  (cost=0.28..9490.00 rows=333333 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > (e.a + 1))",
        ],
    ),
    "comma join into an index on an expression of two operators": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, k where k.a <= e.a * 2 - 1",
        [
            "Nested Loop  (cost=0.28..9492.50 rows=333333 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.15 rows=333 width=7)",
            "        Index Cond: (a <= ((e.a * 2) - 1))",
        ],
    ),
    "nested loop left join into an index bounded by expressions on both sides": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a + 1 < k.a and e.a - 1 > k.a",
        [
            "Nested Loop Left Join  (cost=0.28..3665.00 rows=111111 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..2.54 rows=111 width=7)",
            "        Index Cond: ((a > (e.a + 1)) AND (a < (e.a - 1)))",
        ],
    ),
    # An operand reading the key's own table is no index qual
    # (`match_clause_to_indexcol`): the join's filter over a plain scan.
    "nested loop left join on a key against an expression of its own table": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a + k.a < k.a",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=333333 width=14)",
            "  Join Filter: ((e.a + k.a) < k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Fixed: EXPLAIN ANALYZE counted a parameterized scan's rows only
    # where its Index Cond compared the outer row's bare column.
    "analyze of a nested loop into an index on an expression of the outer side": (
        "RP-914",
        _ANALYSED,
        "explain (analyze, timing off, summary off) select * from e left join k on e.a + 1 < k.a",
        [
            "Nested Loop Left Join  (cost=0.28..9490.00 rows=333333 width=14)"
            " (actual rows=498503 loops=1)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7) (actual rows=1000 loops=1)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)"
            " (actual rows=499 loops=1000)",
            "        Index Cond: (a > (e.a + 1))",
        ],
    ),
    # Fixed (RP-914): the same under the Memoize an expression of few
    # values gets, its cache's counts and its scan's.
    "analyze of a memoize keyed by an expression of the outer side": (
        "RP-914",
        _ANALYSED_INTS,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from r, k where r.a + 1 < k.a",
        [
            "Nested Loop (actual rows=994500 loops=1)",
            "  ->  Seq Scan on r (actual rows=1000 loops=1)",
            "  ->  Memoize (actual rows=994 loops=1000)",
            "        Cache Key: (r.a + 1)",
            "        Cache Mode: binary",
            "        Hits: 990  Misses: 10  Evictions: 0  Overflows: 0  Memory Usage: 380kB",
            "        ->  Index Scan using k_pkey on k (actual rows=994 loops=10)",
            "              Index Cond: (a > (r.a + 1))",
        ],
    ),
    # Fixed (RP-925): VERBOSE of a lone scan prints its output list and
    # qualified names; above a scan it is still open (RP-966).
    "explain verbose prints a scan's output list": (
        "RP-925",
        _ANALYSED,
        "explain verbose select * from k where a > 5",
        [
            "Seq Scan on public.k  (cost=0.00..17.50 rows=995 width=7)",
            "  Output: a, b",
            "  Filter: (k.a > 5)",
        ],
    ),
    "explain verbose of a scan with two conjuncts": (
        "RP-925",
        _ANALYSED,
        "explain verbose select * from k where a > 5 and b <> 'x'",
        [
            "Seq Scan on public.k  (cost=0.00..20.00 rows=995 width=7)",
            "  Output: a, b",
            "  Filter: ((k.a > 5) AND (k.b <> 'x'::text))",
        ],
    ),
    "a scan of an aliased relation": (
        "RP-967",
        _ANALYSED,
        "explain select * from k x where x.a > 5",
        [
            "Seq Scan on k x  (cost=0.00..17.50 rows=995 width=7)",
            "  Filter: (a > 5)",
        ],
    ),
    "explain verbose of an index scan with an expression output": (
        "RP-925",
        _ANALYSED,
        "explain verbose select b, a+1 from k where a = 5",
        [
            "Index Scan using k_pkey on public.k  (cost=0.28..8.29 rows=1 width=7)",
            "  Output: b, (a + 1)",
            "  Index Cond: (k.a = 5)",
        ],
    ),
    "explain verbose of a sort over a scan": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select * from k where a > 5 order by b",
        [
            "Sort  (cost=67.04..69.53 rows=995 width=7)",
            "  Output: a, b",
            "  Sort Key: k.b",
            "  ->  Seq Scan on public.k  (cost=0.00..17.50 rows=995 width=7)",
            "        Output: a, b",
            "        Filter: (k.a > 5)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-966): every node of a join prints
    # its targetlist, qualified, and the join its `Inner Unique`.
    "a join's nodes print their output under verbose": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select * from e join k on e.a = k.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Inner Unique: true",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        Output: k.a, k.b",
            "        ->  Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: k.a, k.b",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-966): a nested loop's nodes printed
    # their targetlists too, and the inner index scan's qual prefixed.
    "a nested loop's nodes print their output under verbose": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select e.b, k.b from e join k on e.a < k.a",
        [
            "Nested Loop  (cost=0.28..9487.50 rows=333333 width=6)",
            "  Output: e.b, k.b",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..6.14 rows=333 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a > e.a)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-966): a join with a WHERE prints
    # every node's targetlist too, the filtered scan's qual prefixed, and
    # the scan under the Hash returns the select list's column first.
    "a join with a where prints its output under verbose": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select e.b, k.b from e join k on e.a = k.a where e.b = 'v1'",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Output: e.b, k.b",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: k.a, k.b",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        Output: e.b, e.a",
            "        ->  Seq Scan on public.e  (cost=0.00..17.50 rows=100 width=7)",
            "              Output: e.b, e.a",
            "              Filter: (e.b = 'v1'::text)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the hashed side's restriction is its
    # scan's Filter, prefixed; a column only the WHERE reads is not needed
    # above the scan, so the Hash returns the join key alone.
    "a join with a where on the hashed side prints its output under verbose": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select e.b, k.b from e join k on e.a = k.a where k.b = 'v1'",
        [
            "Hash Join  (cost=18.75..36.39 rows=100 width=6)",
            "  Output: e.b, k.b",
            "  Inner Unique: true",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        Output: k.b, k.a",
            "        ->  Seq Scan on public.k  (cost=0.00..17.50 rows=100 width=7)",
            "              Output: k.b, k.a",
            "              Filter: (k.b = 'v1'::text)",
        ],
    ),
    "a join with a where on both sides prints its output under verbose": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select e.b from e join k on e.a = k.a where e.b = 'v1' and k.b = 'v2'",
        [
            "Hash Join  (cost=18.75..36.51 rows=10 width=3)",
            "  Output: e.b",
            "  Inner Unique: true",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=100 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.b = 'v1'::text)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=4)",
            "        Output: k.a",
            "        ->  Seq Scan on public.k  (cost=0.00..17.50 rows=100 width=4)",
            "              Output: k.a",
            "              Filter: (k.b = 'v2'::text)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the computed key is a resjunk entry the
    # scan computes, and the Sort printed it parenthesised.
    "explain verbose of a sort on a computed key": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select a from k order by a+1",
        [
            "Sort  (cost=67.33..69.83 rows=1000 width=8)",
            "  Output: a, ((a + 1))",
            "  Sort Key: ((k.a + 1))",
            "  ->  Seq Scan on public.k  (cost=0.00..17.50 rows=1000 width=8)",
            "        Output: a, (a + 1)",
        ],
    ),
    # Fixed (RP-966, in part): a nested loop with a WHERE printed both
    # scans' and its own Output, the Filter and Index Cond prefixed, as
    # PostgreSQL 15.19 does.
    "explain verbose of a nested loop with a where": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select * from e join k on k.a > e.a where e.b = 'v1'",
        [
            "Nested Loop  (cost=0.28..1000.75 rows=33333 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=100 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.b = 'v1'::text)",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..6.50 rows=333 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a > e.a)",
        ],
    ),
    # Measured on PostgreSQL 15.19: a nested loop's Join Filter prefixed,
    # and its Materialize's and the scans' Output.
    "explain verbose of a nested loop with a join filter": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select * from e join k on e.a <> k.a",
        [
            "Nested Loop  (cost=0.00..15032.50 rows=999000 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        Output: k.a, k.b",
            "        ->  Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: k.a, k.b",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966).
    "explain verbose of a nested loop whose inner filter reads both relations": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select k.b, e.a from e left join k on e.a < k.a and e.b <> k.b",
        [
            "Nested Loop Left Join  (cost=0.28..9990.00 rows=300000 width=7)",
            "  Output: k.b, e.a",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..6.98 rows=300 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a > e.a)",
            "        Filter: (e.b <> k.b)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-966): a WHERE conjunct reading both
    # relations is the hash join's `Join Filter`.
    "explain verbose of a hash join whose where reads both relations": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select k.b, e.a from e join k on e.a = k.a where e.b <> k.b",
        [
            "Hash Join  (cost=27.50..45.14 rows=900 width=7)",
            "  Output: k.b, e.a",
            "  Inner Unique: true",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (e.b <> k.b)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        Output: k.b, k.a",
            "        ->  Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: k.b, k.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-966): a WHERE conjunct reading both
    # relations is the parameterised inner index scan's `Filter`.
    "explain verbose of a nested loop whose where reads both relations": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select k.b, e.a from e join k on e.a < k.a where e.b <> k.b",
        [
            "Nested Loop  (cost=0.28..9990.00 rows=300000 width=7)",
            "  Output: k.b, e.a",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..6.98 rows=300 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a > e.a)",
            "        Filter: (e.b <> k.b)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the ON and the WHERE comparison are
    # one `Join Filter`, the columns both read in the Materialize's Output.
    "explain verbose of a materialized loop whose where reads both relations": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select k.b, e.a from e join k on e.a <> k.a where e.b <> k.b",
        [
            "Nested Loop  (cost=0.00..17532.50 rows=899100 width=7)",
            "  Output: k.b, e.a",
            "  Join Filter: ((e.a <> k.a) AND (e.b <> k.b))",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        Output: k.b, k.a",
            "        ->  Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: k.b, k.a",
        ],
    ),
    # Measured on PostgreSQL 15.19: a WHERE comparing an expression of one
    # relation with the other's column is the inner index scan's
    # `Index Cond`, the ON its `Filter`, every node's Output printed.
    "explain verbose of a nested loop whose where compares an expression": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select k.b, e.a from e join k on e.a <> k.a where length(e.b) < k.a",
        [
            "Nested Loop  (cost=0.28..10322.50 rows=333000 width=7)",
            "  Output: k.b, e.a",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..6.98 rows=333 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a > length(e.b))",
            "        Filter: (e.a <> k.a)",
        ],
    ),
    # Measured on PostgreSQL 15.19: a WHERE expression over both relations
    # is the parameterised inner index scan's `Filter`, prefixed.
    # Fixed (RP-966, in part; measured on PostgreSQL 15.19, 2026-11-18): a
    # join of three relations printed every node's `Output` under VERBOSE.
    "explain verbose of a join of three relations": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b from e join k on e.a = k.a"
        " join e e2 on e2.a = e.a",
        [
            "Hash Join",
            "  Output: e.b",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Join",
            "        Output: e.b, e.a, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.a",
            "  ->  Hash",
            "        Output: e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.a",
        ],
    ),
    # Fixed (RP-966, in part; measured on PostgreSQL 15.19, 2026-11-18): a
    # chain of four relations, a column needed above a join only while a
    # relation of its equivalence class is outside it.
    "explain verbose of a join of four relations": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e3.a from e join k on e.a = k.a"
        " join e e2 on e2.a = e.a join e e3 on e3.b = e2.b",
        [
            "Hash Join",
            "  Output: e.b, e3.a",
            "  Hash Cond: (e2.b = e3.b)",
            "  ->  Hash Join",
            "        Output: e.b, e2.b",
            "        Hash Cond: (e.a = e2.a)",
            "        ->  Hash Join",
            "              Output: e.b, e.a, k.a",
            "              Inner Unique: true",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b",
            "              ->  Hash",
            "                    Output: k.a",
            "                    ->  Seq Scan on public.k",
            "                          Output: k.a",
            "        ->  Hash",
            "              Output: e2.a, e2.b",
            "              ->  Seq Scan on public.e e2",
            "                    Output: e2.a, e2.b",
            "  ->  Hash",
            "        Output: e3.a, e3.b",
            "        ->  Seq Scan on public.e e3",
            "              Output: e3.a, e3.b",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a join on an expression
    # printed every node's `Output` under VERBOSE (fixed: the ON's
    # expression sides' columns are needed below the join).
    "explain verbose of a join on an expression": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b from e join k on e.a = k.a + 1",
        [
            "Hash Join",
            "  Output: e.b",
            "  Hash Cond: ((k.a + 1) = e.a)",
            "  ->  Seq Scan on public.k",
            "        Output: k.a, k.b",
            "  ->  Hash",
            "        Output: e.b, e.a",
            "        ->  Seq Scan on public.e",
            "              Output: e.b, e.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a nested loop over a
    # Materialize, the ON an expression, prints every node's `Output`.
    "explain verbose of a materialized loop on an expression": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b from e join k on e.a < k.a + 1",
        [
            "Nested Loop",
            "  Output: e.b",
            "  Join Filter: (e.a < (k.a + 1))",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b",
            "  ->  Materialize",
            "        Output: k.a",
            "        ->  Seq Scan on public.k",
            "              Output: k.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a chain of three
    # relations with a WHERE prints every node's `Output`, a filtered
    # scan its `Filter` prefixed.
    "explain verbose of a three-way join with a where": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e join k on e.a = k.a "
        "join e e2 on e2.a = e.a where e.b <> 'x'",
        [
            "Hash Join",
            "  Output: e.b, k.b",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Join",
            "        Output: e.b, e.a, k.b, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "              Filter: (e.b <> 'x'::text)",
            "        ->  Hash",
            "              Output: k.b, k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.b, k.a",
            "  ->  Hash",
            "        Output: e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a hashed scan's filter
    # reads a column its `Output` leaves out.
    "explain verbose of a three-way join filtering the hashed relation": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b from e join k on e.a = k.a "
        "join e e2 on e2.a = e.a where k.b <> 'x' and k.a > 5",
        [
            "Hash Join",
            "  Output: e.b, e2.b",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Join",
            "        Output: e.b, e.a, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.a",
            "                    Filter: ((k.b <> 'x'::text) AND (k.a > 5))",
            "  ->  Hash",
            "        Output: e2.b, e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.b, e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): an outer join in a chain
    # prints every node's `Output` too.
    "explain verbose of a three-way join ending in a left join": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b from e join k on e.a = k.a "
        "left join e e2 on e2.a = k.a",
        [
            "Hash Left Join",
            "  Output: e.b, e2.b",
            "  Hash Cond: (k.a = e2.a)",
            "  ->  Hash Join",
            "        Output: e.b, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.a",
            "  ->  Hash",
            "        Output: e2.b, e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.b, e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a LEFT JOIN below an inner
    # join of a chain prints every node's `Output`, its ON's columns kept
    # only while the join above still needs them.
    "explain verbose of a three-way join over a left join": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e left join k on e.a = k.a "
        "join e e2 on e2.a = e.a",
        [
            "Hash Join",
            "  Output: e.b, k.b",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Left Join",
            "        Output: e.b, e.a, k.b",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.b, k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.b, k.a",
            "  ->  Hash",
            "        Output: e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): two LEFT JOINs in a chain.
    "explain verbose of a chain of two left joins": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b, e2.b from e left join k on e.a = k.a "
        "left join e e2 on e2.a = e.a",
        [
            "Hash Left Join",
            "  Output: e.b, k.b, e2.b",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Left Join",
            "        Output: e.b, e.a, k.b",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.b, k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.b, k.a",
            "  ->  Hash",
            "        Output: e2.b, e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.b, e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a FULL JOIN atop a chain
    # hashes its right relation alone, as a LEFT JOIN does.
    "explain verbose of a chain ending in a full join": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b from e join k on e.a = k.a "
        "full join e e2 on e2.a = k.a",
        [
            "Hash Full Join",
            "  Output: e.b, e2.b",
            "  Hash Cond: (k.a = e2.a)",
            "  ->  Hash Join",
            "        Output: e.b, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.a",
            "  ->  Hash",
            "        Output: e2.b, e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.b, e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a FULL JOIN below another
    # FULL JOIN keeps the ON's columns its nullable sides need above.
    "explain verbose of a chain of full joins": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b, e3.b from e full join k on e.a = k.a "
        "full join e e2 on e2.a = k.a full join e e3 on e3.a = e.a",
        [
            "Hash Full Join",
            "  Output: e.b, e2.b, e3.b",
            "  Hash Cond: (e.a = e3.a)",
            "  ->  Hash Full Join",
            "        Output: e.b, e.a, e2.b",
            "        Hash Cond: (k.a = e2.a)",
            "        ->  Hash Full Join",
            "              Output: e.b, e.a, k.a",
            "              Inner Unique: true",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b",
            "              ->  Hash",
            "                    Output: k.a",
            "                    ->  Seq Scan on public.k",
            "                          Output: k.a",
            "        ->  Hash",
            "              Output: e2.b, e2.a",
            "              ->  Seq Scan on public.e e2",
            "                    Output: e2.b, e2.a",
            "  ->  Hash",
            "        Output: e3.b, e3.a",
            "        ->  Seq Scan on public.e e3",
            "              Output: e3.b, e3.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a LEFT JOIN's ON reading
    # a FULL JOIN's side below it reduces nothing.
    "explain verbose of a left join over a full join": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b from e full join k on e.a = k.a "
        "left join e e2 on e2.a = k.a",
        [
            "Hash Left Join",
            "  Output: e.b, e2.b",
            "  Hash Cond: (k.a = e2.a)",
            "  ->  Hash Full Join",
            "        Output: e.b, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.a",
            "  ->  Hash",
            "        Output: e2.b, e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.b, e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a FULL JOIN's ON reading
    # a LEFT JOIN's nullable side reduces nothing.
    "explain verbose of a full join over a left join": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b from e left join k on e.a = k.a "
        "full join e e2 on e2.a = k.a",
        [
            "Hash Full Join",
            "  Output: e.b, e2.b",
            "  Hash Cond: (k.a = e2.a)",
            "  ->  Hash Left Join",
            "        Output: e.b, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.a",
            "  ->  Hash",
            "        Output: e2.b, e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.b, e2.a",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster): a
    # Merge Join under a LIMIT returns the ORDER BY's resjunk key, its
    # index-ordered side its physical target list and its sorted side only
    # what the join needs.
    # A private PostgreSQL 15.20 cluster: RP-1103's Nested Loop Left Join
    # under VERBOSE.
    "explain verbose of a left join whose where fixes its outer key": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (costs off, verbose) select e.b, k.b from e left join k on e.a = k.a "
        "where e.a = 3",
        [
            "Nested Loop Left Join",
            "  Output: e.b, k.b",
            "  Inner Unique: true",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b",
            "        Filter: (e.a = 3)",
            "  ->  Index Scan using k_pkey on public.k",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = 3)",
        ],
    ),
    "explain verbose of a merge join under a limit": (
        "RP-966",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e join k on e.a = k.a "
        "order by k.a limit 10",
        [
            "Limit",
            "  Output: e.b, k.b, k.a",
            "  ->  Merge Join",
            "        Output: e.b, k.b, k.a",
            "        Merge Cond: (k.a = e.a)",
            "        ->  Index Scan using k_pkey on public.k",
            "              Output: k.a, k.b",
            "        ->  Sort",
            "              Output: e.b, e.a",
            "              Sort Key: e.a",
            "              ->  Seq Scan on public.e",
            "                    Output: e.b, e.a",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster): an
    # Index Only Scan returns its index's target list.
    "explain verbose of a merge join over an index only scan": (
        "RP-966",
        _ANALYSED,
        "explain (verbose, costs off) select e.b from e join k on e.a = k.a "
        "order by k.a limit 10 offset 2",
        [
            "Limit",
            "  Output: e.b, k.a",
            "  ->  Merge Join",
            "        Output: e.b, k.a",
            "        Merge Cond: (k.a = e.a)",
            "        ->  Index Only Scan using k_pkey on public.k",
            "              Output: k.a",
            "        ->  Sort",
            "              Output: e.b, e.a",
            "              Sort Key: e.a",
            "              ->  Seq Scan on public.e",
            "                    Output: e.b, e.a",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster): a
    # descending merge reads the index backward and sorts its other side
    # descending; a WHERE conjunct is the sorted scan's `Filter`.
    "explain verbose of a descending merge join with a where": (
        "RP-966",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e join k on e.a = k.a "
        "where e.b <> 'v1' order by k.a desc limit 10",
        [
            "Limit",
            "  Output: e.b, k.b, k.a",
            "  ->  Merge Join",
            "        Output: e.b, k.b, k.a",
            "        Merge Cond: (k.a = e.a)",
            "        ->  Index Scan Backward using k_pkey on public.k",
            "              Output: k.a, k.b",
            "        ->  Sort",
            "              Output: e.b, e.a",
            "              Sort Key: e.a DESC",
            "              ->  Seq Scan on public.e",
            "                    Output: e.b, e.a",
            "                    Filter: (e.b <> 'v1'::text)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster): a
    # top-N Sort over a hash join returns the join's target list and the
    # resjunk key, which the hashed side's scan returns too.
    "explain verbose of a sorted hash join under a limit": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b from e join k on e.a = k.a "
        "where k.b = 'v2' order by k.a limit 10",
        [
            "Limit",
            "  Output: e.b, k.a",
            "  ->  Sort",
            "        Output: e.b, k.a",
            "        Sort Key: k.a",
            "        ->  Hash Join",
            "              Output: e.b, k.a",
            "              Inner Unique: true",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b",
            "              ->  Hash",
            "                    Output: k.a",
            "                    ->  Seq Scan on public.k",
            "                          Output: k.a",
            "                          Filter: (k.b = 'v2'::text)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster): the same
    # over a LEFT JOIN, ordered by the preserved side.
    "explain verbose of a sorted left join under a limit": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e left join k on e.a = k.a "
        "order by e.a limit 10",
        [
            "Limit",
            "  Output: e.b, k.b, e.a",
            "  ->  Sort",
            "        Output: e.b, k.b, e.a",
            "        Sort Key: e.a",
            "        ->  Hash Left Join",
            "              Output: e.b, k.b, e.a",
            "              Inner Unique: true",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b",
            "              ->  Hash",
            "                    Output: k.b, k.a",
            "                    ->  Seq Scan on public.k",
            "                          Output: k.b, k.a",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster; found
    # while working RP-966): the merge in the ORDER BY's order beats a
    # bounded Sort over the hash join under a LIMIT.
    "an order by under a limit over a join is a merge join": (
        "RP-1099",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a order by k.a limit 10",
        [
            "Limit",
            "  ->  Merge Join",
            "        Merge Cond: (k.a = e.a)",
            "        ->  Index Scan using k_pkey on k",
            "        ->  Sort",
            "              Sort Key: e.a",
            "              ->  Seq Scan on e",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster; found
    # while working RP-966): the nested loop under the bounded Sort reads
    # its inner side through the index, parameterised by the outer row.
    "an order by under a limit over an inequality join reads the index": (
        "RP-1099",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a < k.a order by e.b limit 5",
        [
            "Limit",
            "  ->  Sort",
            "        Sort Key: e.b",
            "        ->  Nested Loop",
            "              ->  Seq Scan on e",
            "              ->  Index Scan using k_pkey on k",
            "                    Index Cond: (a > e.a)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-27, a private cluster): over
    # two tables never analysed, the nested loop reading the ORDER BY's index outer, its inner
    # materialised, is the cheapest to start.
    "an order by under a limit over a never-analysed join reads the index": (
        "RP-1099:fixed",
        _NEVER_ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a order by k.a limit 3",
        [
            "Limit  (cost=0.15..57.52 rows=3 width=68)",
            "  ->  Nested Loop  (cost=0.15..24286.58 rows=1270 width=68)",
            "        Join Filter: (e.a = k.a)",
            "        ->  Index Scan using k_pkey on k  (cost=0.15..67.20 rows=1270 width=36)",
            "        ->  Materialize  (cost=0.00..29.05 rows=1270 width=36)",
            "              ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-27, a private cluster): over
    # two tables never analysed, the same with the index read backward.
    "a descending order by under a limit over a never-analysed join reads the index backward": (
        "RP-1099:fixed",
        _NEVER_ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a order by k.a desc limit 3",
        [
            "Limit  (cost=0.15..57.52 rows=3 width=68)",
            "  ->  Nested Loop  (cost=0.15..24286.58 rows=1270 width=68)",
            "        Join Filter: (e.a = k.a)",
            "        ->  Index Scan Backward using k_pkey on k"
            "  (cost=0.15..67.20 rows=1270 width=36)",
            "        ->  Materialize  (cost=0.00..29.05 rows=1270 width=36)",
            "              ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-27, a private cluster): over
    # two tables never analysed, a bounded Sort over the hash right join, the OFFSET read past.
    "an order by under a limit over a never-analysed left join sorts the hash join": (
        "RP-1099:fixed",
        _NEVER_ANALYSED,
        "explain select e.b, k.b from k left join e on e.a = k.a order by k.a limit 3 offset 2",
        [
            "Limit  (cost=85.72..85.73 rows=3 width=68)",
            "  ->  Sort  (cost=85.71..88.89 rows=1270 width=68)",
            "        Sort Key: k.a",
            "        ->  Hash Right Join  (cost=38.58..64.62 rows=1270 width=68)",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
            "              ->  Hash  (cost=22.70..22.70 rows=1270 width=36)",
            "                    ->  Seq Scan on k  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-27, a private cluster): over
    # two tables never analysed, JSON prints the backward scan as an `Index Scan` whose
    # `Scan Direction` is `Backward`.
    "a backward index scan in json is an index scan of that direction": (
        "RP-1099:fixed",
        _NEVER_ANALYSED,
        "explain (costs off, format json) select e.b, k.b from e join k on e.a = k.a "
        "order by k.a desc limit 3",
        [
            "[\n"
            "  {\n"
            '    "Plan": {\n'
            '      "Node Type": "Limit",\n'
            '      "Parallel Aware": false,\n'
            '      "Async Capable": false,\n'
            '      "Plans": [\n'
            "        {\n"
            '          "Node Type": "Nested Loop",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Join Type": "Inner",\n'
            '          "Inner Unique": false,\n'
            '          "Join Filter": "(e.a = k.a)",\n'
            '          "Plans": [\n'
            "            {\n"
            '              "Node Type": "Index Scan",\n'
            '              "Parent Relationship": "Outer",\n'
            '              "Parallel Aware": false,\n'
            '              "Async Capable": false,\n'
            '              "Scan Direction": "Backward",\n'
            '              "Index Name": "k_pkey",\n'
            '              "Relation Name": "k",\n'
            '              "Alias": "k"\n'
            "            },\n"
            "            {\n"
            '              "Node Type": "Materialize",\n'
            '              "Parent Relationship": "Inner",\n'
            '              "Parallel Aware": false,\n'
            '              "Async Capable": false,\n'
            '              "Plans": [\n'
            "                {\n"
            '                  "Node Type": "Seq Scan",\n'
            '                  "Parent Relationship": "Outer",\n'
            '                  "Parallel Aware": false,\n'
            '                  "Async Capable": false,\n'
            '                  "Relation Name": "e",\n'
            '                  "Alias": "e"\n'
            "                }\n"
            "              ]\n"
            "            }\n"
            "          ]\n"
            "        }\n"
            "      ]\n"
            "    }\n"
            "  }\n"
            "]"
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster): a
    # merge join of two tables never analysed returns from each sorted side
    # only what the join needs, and prints its Sort Keys prefixed.
    "explain verbose of a merge join": (
        "RP-966:fixed",
        _NEVER_ANALYSED,
        "explain (verbose, costs off) select e.a from e join k on e.b = k.b",
        [
            "Merge Join",
            "  Output: e.a",
            "  Merge Cond: (e.b = k.b)",
            "  ->  Sort",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "  ->  Sort",
            "        Output: k.b",
            "        Sort Key: k.b",
            "        ->  Seq Scan on public.k",
            "              Output: k.b",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster).
    "explain verbose of a merge join of every column": (
        "RP-966:fixed",
        _NEVER_ANALYSED,
        "explain (verbose, costs off) select * from e join k on e.b = k.b",
        [
            "Merge Join",
            "  Output: e.a, e.b, k.a, k.b",
            "  Merge Cond: (e.b = k.b)",
            "  ->  Sort",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "  ->  Sort",
            "        Output: k.a, k.b",
            "        Sort Key: k.b",
            "        ->  Seq Scan on public.k",
            "              Output: k.a, k.b",
        ],
    ),
    # Measured on PostgreSQL 15.20 (2026-11-25, a private cluster).
    "explain verbose of a merge left join": (
        "RP-966:fixed",
        _NEVER_ANALYSED,
        "explain (verbose, costs off) select e.a from e left join k on e.b = k.b",
        [
            "Merge Left Join",
            "  Output: e.a",
            "  Merge Cond: (e.b = k.b)",
            "  ->  Sort",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "  ->  Sort",
            "        Output: k.b",
            "        Sort Key: k.b",
            "        ->  Seq Scan on public.k",
            "              Output: k.b",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): an inner
    # join above a FULL JOIN reduces it to a right join hashing `k`.
    # (`Inner Unique` prints under VERBOSE only: not in this plan, as
    # measured again on a private PostgreSQL 15.20 cluster, 2026-11-26.)
    # Drawn so over the analysed tables since the join order search priced
    # them (2026-11-28, RP-1064 and RP-1059 (1)).
    "a full join an inner join reduces hashes its unique side": (
        "RP-1064:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, e2.b from e full join k on e.a = k.a "
        "join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (k.a = e2.a)",
            "  ->  Hash Right Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-26, RP-1064):
    # over tables never analysed, the join order search plans the FULL JOIN
    # the inner join above reduces to `k LEFT JOIN e`, a Hash Right Join
    # hashing `k`, and joins it to `e e2` with the pair hashed.
    "a full join an inner join reduces over never-analysed tables hashes its preserved side": (
        "RP-1064:fixed",
        _NEVER_ANALYSED,
        "explain (costs off) select e.b, e2.b from e full join k on e.a = k.a "
        "join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e2.a = k.a)",
            "  ->  Seq Scan on e e2",
            "  ->  Hash",
            "        ->  Hash Right Join",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
        ],
    ),
    # The same join written as the LEFT JOIN it reduces to (measured as
    # above).
    "a left join below an inner join over never-analysed tables hashes its preserved side": (
        "RP-1064:fixed",
        _NEVER_ANALYSED,
        "explain (costs off) select e.b, e2.b from k left join e on e.a = k.a "
        "join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e2.a = k.a)",
            "  ->  Seq Scan on e e2",
            "  ->  Hash",
            "        ->  Hash Right Join",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-26, found
    # while working RP-1064): a FULL JOIN `reduce_outer_joins` makes a LEFT
    # JOIN to a unique key nothing reads is removed, as a written one is;
    # here it was kept until RP-1118 was fixed.
    "a full join a where reduces to a removable left join is removed": (
        "RP-1118:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e full join k on e.a = k.a where e.a > 0",
        ["Seq Scan on e", "  Filter: (a > 0)"],
    ),
    "a full join an inner join reduces to a removable left join is removed": (
        "RP-1118:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, e2.b from e full join k on e.a = k.a "
        "join e e2 on e2.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-27, found
    # while working RP-1118): `reduce_outer_joins_pass2` flipped a RIGHT
    # join into the LEFT join of its sides swapped, which
    # `remove_useless_joins` then removed, a written one or a FULL join
    # reduced to one; here it was kept, until RP-1166.
    "a right join to a key nothing reads is removed": (
        "RP-1166",
        _ANALYSED,
        "explain (costs off) select e.b from k right join e on e.a = k.a",
        ["Seq Scan on e"],
    ),
    "a full join a where reduces to a removable right join is removed": (
        "RP-1166",
        _ANALYSED,
        "explain (costs off) select e.b from k full join e on e.a = k.a where e.a > 0",
        ["Seq Scan on e", "  Filter: (a > 0)"],
    ),
    # Measured there too (2026-11-29, RP-1166): a RIGHT USING join's merged
    # column is its kept side's, so reading it reads no inner row; and a
    # RIGHT join nested under another one is removed inside it.
    "a right using join reading its merged column is removed": (
        "RP-1166",
        _ANALYSED,
        "explain (costs off) select a from k right join e using (a)",
        ["Seq Scan on e"],
    ),
    "a right join nested in a right join is removed": (
        "RP-1166",
        _REMOVABLE,
        "explain (costs off) select u.b from (k right join e on e.a = k.a)"
        " right join u on u.a = e.a",
        [
            "Hash Right Join",
            "  Hash Cond: (e.a = u.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on u",
        ],
    ),
    # Measured there too: a FULL USING join reduced to a LEFT join is
    # removed when nothing reads its merged column, `COALESCE(e.a, k.a)`,
    # which reads the inner side.
    "a full using join a where reduces to a removable left join is removed": (
        "RP-1168:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e full join k using (a) where e.a > 0",
        ["Seq Scan on e", "  Filter: (a > 0)"],
    ),
    # Measured there too: reduced to a RIGHT join it is removed the same
    # way, and one that reads the merged column is kept, a `Hash Left Join`.
    "a full using join a where reduces to a removable right join is removed": (
        "RP-1168:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from k full join e using (a) where e.a > 0",
        ["Seq Scan on e", "  Filter: (a > 0)"],
    ),
    "a reduced full using join whose merged column is read is kept": (
        "RP-1168:fixed",
        _ANALYSED,
        "explain (costs off) select a from e full join k using (a) where e.a > 0",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "        Filter: (a > 0)",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    # Measured there too: a USING join's equality is its Hash Cond, and a
    # FULL USING join's merged column is `COALESCE` of its sides. Both
    # printed nothing until RP-1167 was fixed.
    "a using join prints its hash cond": (
        "RP-1167:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e left join k using (b)",
        [
            "Hash Left Join",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a full using join prints its hash cond and its merged column's filter": (
        "RP-1167:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e full join k using (a) where a > 0",
        [
            "Hash Full Join",
            "  Hash Cond: (e.a = k.a)",
            "  Filter: (COALESCE(e.a, k.a) > 0)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1167): a USING join plans as its ON form, which parse analysis
    # makes it; each ON form below plans so here too.
    "a right using join hashes its preserved side as its on form does": (
        "RP-1337",
        _ANALYSED,
        "explain (costs off) select * from e right join k using (a)",
        [
            "Hash Right Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a using join with a where on one side is joined in its on form's order": (
        "RP-1337",
        _ANALYSED,
        "explain (costs off) select * from e join k using (b) where k.a > 3",
        [
            "Hash Join",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k",
            "        Filter: (a > 3)",
            "  ->  Hash",
            "        ->  Seq Scan on e",
        ],
    ),
    "a using join's merged column constant reaches both sides": (
        "RP-1337",
        _ANALYSED,
        "explain (costs off) select * from e join k using (a) where a = 5",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: (a = 5)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 5)",
        ],
    ),
    "a using join's filtered subquery side is pulled up": (
        "RP-1337",
        _ANALYSED,
        "explain (costs off) select e.b from e "
        "join (select a, b from k where b = 'v1') s using (a)",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # Measured there too: a FULL join's merged column, and a COALESCE of
    # its two sides' columns, group as `COALESCE(e.a, k.a)`.
    "a full using join's merged group key prints its coalesce": (
        "RP-1338",
        _ANALYSED,
        "explain (costs off) select a, count(*) from e full join k using (a) group by a",
        [
            "HashAggregate",
            "  Group Key: COALESCE(e.a, k.a)",
            "  ->  Hash Full Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    "a coalesce group key over a full join prints its columns": (
        "RP-1338",
        _ANALYSED,
        "explain (costs off) select coalesce(e.a, k.a), count(*) "
        "from e full join k on e.a = k.a group by 1",
        [
            "HashAggregate",
            "  Group Key: COALESCE(e.a, k.a)",
            "  ->  Hash Full Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    # Measured there too: the LEFT JOIN nothing reads is removed and the IN
    # sublink pulled up into a semi join.
    "an in sublink over a removable left join is a semi join": (
        "RP-1339",
        _ANALYSED_THIRTY,
        "explain (costs off) select e.b from e left join k on e.a = k.a "
        "where e.a in (select a from s)",
        [
            "Hash Semi Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): an outer
    # join's Hash Cond clauses each put the outer side's column first; the
    # server switched only a one-clause cond until RP-1062 was fixed.
    "an outer join's two-clause hash cond puts the outer column first": (
        "RP-1062:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, e2.b from e full join e e2 on e2.a = e.a and e2.b = e.b",
        [
            "Hash Full Join",
            "  Hash Cond: ((e.a = e2.a) AND (e.b = e2.b))",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): a RIGHT
    # JOIN atop a chain keeps the chain outer and hashes the preserved side.
    # Drawn so over the analysed tables since the join order search priced
    # them (2026-11-28, RP-1063 and RP-1059 (1)).
    "a right join atop a chain hashes its preserved relation": (
        "RP-1063:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, e2.b from e join k on e.a = k.a "
        "right join e e2 on e2.a = k.a",
        [
            "Hash Right Join",
            "  Hash Cond: (k.a = e2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-26, RP-1063):
    # over tables never analysed, the join order search plans a RIGHT JOIN
    # atop a chain, the pair first, and hashes the preserved relation,
    # unique on its key, under a Hash Right Join.
    "a right join atop a never-analysed chain hashes its unique preserved relation": (
        "RP-1063:fixed",
        _NEVER_ANALYSED,
        "explain (costs off) select e.b, k2.b from e join k on e.a = k.a "
        "right join k k2 on k2.a = e.a",
        [
            "Hash Right Join",
            "  Hash Cond: (e.a = k2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    # The same join written as a LEFT JOIN to a parenthesised pair, which
    # PostgreSQL plans alike (measured as above).
    "a left join to a never-analysed parenthesised pair hashes its unique preserved relation": (
        "RP-1063:fixed",
        _NEVER_ANALYSED,
        "explain (costs off) select e.b, k2.b from k k2 left join "
        "(e join k on e.a = k.a) on k2.a = e.a",
        [
            "Hash Right Join",
            "  Hash Cond: (e.a = k2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): a LEFT
    # JOIN to a unique key whose columns nothing reads is removed.
    "a left join nothing reads is removed": (
        "RP-1060",
        _ANALYSED,
        "explain (costs off) select e.b from e left join k on e.a = k.a",
        ["Seq Scan on e"],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1060): the
    # shapes `join_is_removable` removes and keeps.
    "a left join to a unique index's table nothing reads is removed": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join u on e.a = u.a",
        ["Seq Scan on e"],
    ),
    "a left join whose on fixes the key to a constant is removed": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join k on k.a = 3",
        ["Seq Scan on e"],
    ),
    "a left join on a key of another integer type is removed": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join h on e.a = h.a",
        ["Seq Scan on e"],
    ),
    "a left join on an expression of the outer side is removed": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join k on e.a + 1 = k.a",
        ["Seq Scan on e"],
    ),
    "a left join using the key nothing reads is removed": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select a from e left join k using (a)",
        ["Seq Scan on e"],
    ),
    "two left joins nothing reads are both removed": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join k on e.a = k.a left join u on u.a = e.a",
        ["Seq Scan on e"],
    ),
    "a left join only another join's on reads is removed": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b, k.b from e left join k on e.a = k.a "
        "left join k k2 on k2.a = k.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a left join to a table not unique on its on is kept": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join e e2 on e.a = e2.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    "a left join the where reads is kept": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join k on e.a = k.a where k.b is null",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  Filter: (k.b IS NULL)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a removed left join's scan is priced as the outer relation's": (
        "RP-1060",
        _REMOVABLE,
        "explain select e.b from e left join k on e.a = k.a",
        ["Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)"],
    ),
    "a removed left join leaves its group keys qualified": (
        "RP-1060",
        _REMOVABLE,
        "explain (costs off) select e.b, count(*) from e left join k on e.a = k.a group by e.b",
        ["HashAggregate", "  Group Key: e.b", "  ->  Seq Scan on e"],
    ),
    "a removed left join leaves its verbose output qualified": (
        "RP-1060",
        _REMOVABLE,
        "explain (verbose, costs off) select e.b from e left join k on e.a = k.a",
        ["Seq Scan on public.e", "  Output: e.b"],
    ),
    "a removed left join leaves its verbose sort qualified": (
        "RP-1060",
        _REMOVABLE,
        "explain (verbose, costs off) select e.b from e left join k on e.a = k.a order by e.a + 1",
        [
            "Sort",
            "  Output: e.b, ((e.a + 1))",
            "  Sort Key: ((e.a + 1))",
            "  ->  Seq Scan on public.e",
            "        Output: e.b, (e.a + 1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1060, and while fixing RP-1106): a view, an inlined CTE and a FROM
    # subquery are pulled up and their join removed as a table's is; one
    # with no FROM is a single row, whose join is removed whatever its ON.
    "a left join to a view nothing reads is removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join kv on kv.a = e.a",
        ["Seq Scan on e"],
    ),
    "a left join to a one-row cte nothing reads is removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) with k as (select 1 as a) select e.b from e left join k on k.a = e.a",
        ["Seq Scan on e"],
    ),
    "a left join to a subquery of one table nothing reads is removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join (select * from k) s on s.a = e.a",
        ["Seq Scan on e"],
    ),
    "a left join to a subquery renaming its columns is removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join (select * from k) s(x, y) on s.x = e.a",
        ["Seq Scan on e"],
    ),
    "a left join to a view renaming the key under a where is removed": (
        "RP-1106:fixed",
        _PULLED,
        "explain (costs off) select e.b from e left join kw on kw.x = e.a",
        ["Seq Scan on e"],
    ),
    "a left join to a view whose where fixes the key is removed": (
        "RP-1106:fixed",
        _PULLED,
        "explain (costs off) select e.b from e left join uv on uv.b = e.b",
        ["Seq Scan on e"],
    ),
    "a left join to a view over a view is removed": (
        "RP-1106:fixed",
        _PULLED,
        "explain (costs off) select e.b from e left join kv2 on kv2.z = e.a",
        ["Seq Scan on e"],
    ),
    "a left join to a view nothing reads is removed under a where": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join kv on kv.a = e.a where e.a > 5",
        ["Seq Scan on e", "  Filter: (a > 5)"],
    ),
    "two left joins to one view are both removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join kv on kv.a = e.a "
        "left join kv kv2 on kv2.a = e.a",
        ["Seq Scan on e"],
    ),
    "a left join using the key of a subquery is removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select a from e left join (select * from k) s using (a)",
        ["Seq Scan on e"],
    ),
    "a left join to an inlined cte of one table is removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) with c as (select * from k) select e.b from e "
        "left join c on c.a = e.a",
        ["Seq Scan on e"],
    ),
    "two left joins to a not materialized cte are both removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) with c as not materialized (select * from k) select e.b from e "
        "left join c on c.a = e.a left join c c2 on c2.a = e.a",
        ["Seq Scan on e"],
    ),
    "a left join to a one-row subquery is removed whatever its on": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join (select 1 as a) s on random() > 0.5",
        ["Seq Scan on e"],
    ),
    "a left join to a one-row subquery of two columns is removed": (
        "RP-1106:fixed",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join (select 1 as a, 2 as b) s "
        "on s.a = e.a and s.b = 2",
        ["Seq Scan on e"],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1106): a view a query reads is pulled up and hashed on its ON, a
    # subquery's join keeps its own cond, and a MATERIALIZED CTE is a CTE
    # Scan (RP-1158, fixed: it was a Subquery Scan with no Hash Cond).
    "a left join to a view a query reads hashes on its on": (
        "RP-1157",
        _REMOVABLE,
        "explain (costs off) select e.b, kv.b from e left join kv on kv.a = e.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a left join to a subquery of a join keeps each on in its join": (
        "RP-1157",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join (select k.a from k join u on u.a = k.a) s "
        "on s.a = e.a",
        [
            "Hash Right Join",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Hash Join",
            "        Hash Cond: (k.a = u.a)",
            "        ->  Seq Scan on k",
            "        ->  Hash",
            "              ->  Seq Scan on u",
            "  ->  Hash",
            "        ->  Seq Scan on e",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-29): what
    # else `pull_up_subqueries` does to a JOIN's side (RP-1157) -- a CTE
    # read once, a view over a view, a view's WHERE on the nullable side
    # and on the preserved one, and a relation pulled up under a name the
    # query reads already, which EXPLAIN calls `e_1`.
    "a left join to a cte read once hashes on its table": (
        "RP-1157",
        _REMOVABLE,
        "explain (costs off) with c as (select * from k) select e.b, c.b from e "
        "left join c on c.a = e.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a left join to a view over a view hashes on its table": (
        "RP-1157",
        _PULLED,
        "explain (costs off) select e.b, kv2.z from e left join kv2 on kv2.z = e.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a left join to a filtered view filters its table": (
        "RP-1157",
        _PULLED,
        "explain (costs off) select e.b, w.x from e left join kw w on w.x = e.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a filtered view left joined to a table filters its table": (
        "RP-1157",
        _PULLED,
        "explain (costs off) select e.b, w.x from kw w left join e on w.x = e.a",
        [
            "Hash Right Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "subqueries over a table the query reads name it apart": (
        "RP-1157",
        _REMOVABLE,
        "explain (costs off) select e.b, s.b, t.b from e left join (select * from e) s "
        "on s.a = e.a left join (select * from e) t on t.a = e.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = e_2.a)",
            "  ->  Hash Left Join",
            "        Hash Cond: (e.a = e_1.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on e e_1",
            "  ->  Hash",
            "        ->  Seq Scan on e e_2",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-29), found
    # while working RP-1157: a GROUP BY column of a join is printed
    # qualified; the server printed its joined-row key, `k<U+001F>b`
    # (RP-1151, fixed in part with it).
    "a group key over a join is qualified": (
        "RP-1151:fixed",
        _REMOVABLE,
        "explain (costs off) select k.b, count(*) from e join k on k.a = e.a group by k.b",
        [
            "HashAggregate",
            "  Group Key: k.b",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-29), found
    # while working RP-1157, each the same written by hand: an inner join
    # nested in another is one join problem (`deconstruct_jointree`), a
    # security barrier view's trivial Subquery Scan is removed
    # (`trivial_subqueryscan`), an outer join's ON constant on its
    # nullable side is that side's index condition, and a FULL join's
    # filtered subquery is pulled up with its WHERE on its table's scan.
    "an inner join nested in another is joined in the cheapest order": (
        "RP-1325",
        _REMOVABLE,
        "explain (costs off) select e.b, k.b from e join (k join u on u.a = k.a) on k.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (k.a = u.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on u",
        ],
    ),
    "a left join to a security barrier view scans its table": (
        "RP-1326",
        _PULLED,
        "explain (costs off) select e.b, kvs.b from e left join kvs on kvs.a = e.a",
        [
            "Hash Right Join",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e",
        ],
    ),
    "a left join's constant on its nullable side is an index condition": (
        "RP-1327",
        _REMOVABLE,
        "explain (costs off) select e.b, u.b from e left join u on u.a = e.a and u.a = 3",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = u.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Index Scan using u_a on u",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a full join to a filtered subquery filters its table": (
        "RP-1328",
        _REMOVABLE,
        "explain (costs off) select e.b, k.x from e full join "
        "(select a as x from k where b = 'v1') k on k.x = e.a",
        [
            "Hash Full Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a materialized cte is a cte scan": (
        "RP-1158:fixed",
        _REMOVABLE,
        "explain (costs off) with c as materialized (select 1 as a) select e.b from e "
        "left join c on c.a = e.a",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = c.a)",
            "  CTE c",
            "    ->  Result",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  CTE Scan on c",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-27): what
    # the first part of RP-1106 left -- a subquery distinct on its ON's columns
    # (`query_is_distinct_for`), a NATURAL join, and a one-row subquery
    # under ON TRUE whose column the query reads.
    "a left join to a distinct subquery nothing reads is removed": (
        "RP-1106",
        _REMOVABLE,
        "explain (costs off) select e.b from e left join (select distinct a from e) s on s.a = e.a",
        ["Seq Scan on e"],
    ),
    "a natural left join nothing reads is removed": (
        "RP-1106",
        _REMOVABLE,
        "explain (costs off) select e.b from e natural left join k",
        ["Seq Scan on e"],
    ),
    "a left join on true to a one-row subquery the query reads is removed": (
        "RP-1106",
        _REMOVABLE,
        "explain (costs off) select e.b, s.a from e left join (select 1 as a) s on true",
        ["Seq Scan on e"],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-12-01): the rest
    # of RP-1106, and what it leaves.
    "a left join to a subquery distinct on all its on's columns is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e left join (select distinct a, b from k) s on "
        "s.a = e.a and s.b = e.b",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to a distinct on subquery is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e left join (select distinct on (a) a, b from e) "
        "s on s.a = e.a",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to a grouped subquery is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e left join (select b, count(*) as n from k group "
        "by b) s on s.b = e.b",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to an aggregate is removed whatever its on": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e left join (select max(a) as n from k) s on s.n "
        "> e.a",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to a union is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e left join (select a from k union select a from "
        "h) s on s.a = e.a",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to a subquery over a distinct one is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e left join (select a from (select distinct a "
        "from k) d where a > 5) s on s.a = e.a",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to an inlined distinct cte is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) with d as (select distinct a from k) select e.b from e left join "
        "d on d.a = e.a",
        [
            "Seq Scan on e",
        ],
    ),
    "a removed distinct join is priced as its outer side": (
        "RP-1106",
        _PULLED,
        "explain select e.b from e left join (select distinct a from e) s on s.a = e.a",
        [
            "Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    "a star over a natural left join lists its columns": (
        "RP-1106",
        _PULLED,
        "explain (verbose, costs off) select * from e natural left join k",
        [
            "Seq Scan on public.e",
            "  Output: e.a, e.b",
        ],
    ),
    "a star over a using join to a distinct subquery lists the merged column first": (
        "RP-1106",
        _PULLED,
        "explain (verbose, costs off) select * from e left join (select distinct b from k) s "
        "using (b)",
        [
            "Seq Scan on public.e",
            "  Output: e.b, e.a",
        ],
    ),
    "a natural left join over a natural join is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e natural join k natural left join u",
        [
            "Hash Join",
            "  Hash Cond: ((e.a = k.a) AND (e.b = k.b))",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a natural full join reduced to a left join is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b from e natural full join k where e.a = 3",
        [
            "Seq Scan on e",
            "  Filter: (a = 3)",
        ],
    ),
    "a one-row subquery's column is output at the scan": (
        "RP-1106",
        _PULLED,
        "explain (verbose) select e.b, s.a from e left join (select 1 as a) s on true",
        [
            "Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "  Output: e.b, 1",
        ],
    ),
    "a one-row subquery's star is its columns": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select * from e left join (select 1 as a) s on true",
        [
            "Seq Scan on e",
        ],
    ),
    "a one-row subquery is removed under an on its column makes true": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b, s.a from e left join (select 1 as a) s on s.a = 1",
        [
            "Seq Scan on e",
        ],
    ),
    "two one-row subqueries a query reads are both removed": (
        "RP-1106",
        _PULLED,
        "explain (verbose) select e.b, s.a, t.a from e left join (select 1 as a) s on true "
        "left join (select 2 as a) t on true",
        [
            "Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=11)",
            "  Output: e.b, 1, 2",
        ],
    ),
    "a one-row values list a query reads is removed": (
        "RP-1106",
        _PULLED,
        "explain (costs off) select e.b, s.a from e left join (values (1)) s(a) on true",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to a one-row subquery sorted on is removed": (
        "RP-1688",
        _PULLED,
        "explain (costs off) select e.b from e left join (select 1 as a) s on true order by s.a",
        [
            "Sort",
            "  Sort Key: (1)",
            "  ->  Seq Scan on e",
        ],
    ),
    "a left join to a one-row subquery grouped on is removed": (
        "RP-1688",
        _PULLED,
        "explain (costs off) select s.a, count(*) from e left join (select 1 as a) s on true "
        "group by s.a",
        [
            "HashAggregate",
            "  Group Key: 1",
            "  ->  Seq Scan on e",
        ],
    ),
    "a left join to a one-row subquery a where reads is removed": (
        "RP-1688",
        _PULLED,
        "explain (costs off) select e.b from e left join (select 1 as a) s on true where s.a = e.a",
        [
            "Seq Scan on e",
            "  Filter: (1 = a)",
        ],
    ),
    "a left join to a distinct lateral subquery is removed": (
        "RP-1689",
        _PULLED,
        "explain (costs off) select e.b from e left join lateral (select distinct k.a from k "
        "where k.b = e.b) s on s.a = e.a",
        [
            "Seq Scan on e",
        ],
    ),
    "a left join to a distinct set-returning call is removed": (
        "RP-1689",
        _PULLED,
        "explain (costs off) select e.b from e left join (select distinct generate_series(1, "
        "2) as g from k) s on s.g = e.a",
        [
            "Seq Scan on e",
        ],
    ),
    "a cte named as the table it reads is inlined": (
        "RP-1690",
        _PULLED,
        "explain (costs off) with k as (select * from k) select k.a from k",
        [
            "Seq Scan on k",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1060).
    # Measured on a private PostgreSQL 15.20 cluster (RP-1107, fixed): the
    # one-row constant subquery is pulled up and leaves the join tree, its
    # range table entry kept, so the key prints qualified (once `Group
    # Key: e\x1Fb` over a Nested Loop of `e` and `Subquery Scan on x`).
    "a group by over a cross join with a one-row subquery prints its key": (
        "RP-1107:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e, (select 1) x group by e.b",
        ["HashAggregate", "  Group Key: e.b", "  ->  Seq Scan on e"],
    ),
    "a sort above a hash aggregate prints its key": (
        "RP-1108",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e group by e.b order by e.b",
        [
            "Sort",
            "  Sort Key: b",
            "  ->  HashAggregate",
            "        Group Key: b",
            "        ->  Seq Scan on e",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1108): each key's
    # direction, an output alias printed as its column, and a removed
    # join's range table qualifying the key as it does the Group Key.
    "a sort above a hash aggregate prints each key's direction": (
        "RP-1108",
        _ANALYSED,
        "explain (costs off) select e.b as x, count(*) from e group by x "
        "order by x desc nulls last",
        [
            "Sort",
            "  Sort Key: b DESC NULLS LAST",
            "  ->  HashAggregate",
            "        Group Key: b",
            "        ->  Seq Scan on e",
        ],
    ),
    "a sort above a hash aggregate over a removed join qualifies its key": (
        "RP-1108",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e left join k on k.a = e.a "
        "group by e.b order by e.b desc",
        [
            "Sort",
            "  Sort Key: e.b DESC",
            "  ->  HashAggregate",
            "        Group Key: e.b",
            "        ->  Seq Scan on e",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1108): a computed group key prints as its expression (it printed
    # its output column's name), and over two keys PostgreSQL sorts below
    # a GroupAggregate.
    "a hash aggregate over a computed key prints the expression": (
        "RP-1162:fixed",
        _ANALYSED,
        "explain (costs off) select length(e.b), count(*) from e group by length(e.b)",
        ["HashAggregate", "  Group Key: length(b)", "  ->  Seq Scan on e"],
    ),
    "a group by of a column and a computed key ordered by both": (
        "RP-1162",
        _ANALYSED,
        "explain (costs off) select e.b, e.a % 3, count(*) from e "
        "group by e.b, e.a % 3 order by 2, 1",
        [
            "GroupAggregate",
            "  Group Key: ((a % 3)), b",
            "  ->  Sort",
            "        Sort Key: ((a % 3)), b",
            "        ->  Seq Scan on e",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1108): a key the ORDER BY repeats is a redundant pathkey, printed
    # once, over one relation, a join and an aggregate.
    "a sort key repeated prints once": (
        "RP-1163",
        _ANALYSED,
        "explain (costs off) select a, b from e order by b desc, b",
        ["Sort", "  Sort Key: b DESC", "  ->  Seq Scan on e"],
    ),
    "a sort key repeated over a join prints once": (
        "RP-1163",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a order by e.b, k.b, e.b desc",
        [
            "Sort",
            "  Sort Key: e.b, k.b",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    "a sort key repeated above a hash aggregate prints once": (
        "RP-1163",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e group by e.b order by e.b desc, e.b",
        [
            "Sort",
            "  Sort Key: b DESC",
            "  ->  HashAggregate",
            "        Group Key: b",
            "        ->  Seq Scan on e",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1108): JSON names every aggregate `Aggregate`, with its strategy.
    "a hash aggregate in json is an aggregate of the hashed strategy": (
        "RP-1164",
        _ANALYSED,
        "explain (costs off, format json) select e.b, count(*) from e group by e.b",
        [
            "[\n"
            "  {\n"
            '    "Plan": {\n'
            '      "Node Type": "Aggregate",\n'
            '      "Strategy": "Hashed",\n'
            '      "Partial Mode": "Simple",\n'
            '      "Parallel Aware": false,\n'
            '      "Async Capable": false,\n'
            '      "Group Key": ["b"],\n'
            '      "Plans": [\n'
            "        {\n"
            '          "Node Type": "Seq Scan",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Relation Name": "e",\n'
            '          "Alias": "e"\n'
            "        }\n"
            "      ]\n"
            "    }\n"
            "  }\n"
            "]"
        ],
    ),
    "a plain aggregate in json carries its strategy": (
        "RP-1164",
        _ANALYSED,
        "explain (costs off, format json) select count(*) from e",
        [
            "[\n"
            "  {\n"
            '    "Plan": {\n'
            '      "Node Type": "Aggregate",\n'
            '      "Strategy": "Plain",\n'
            '      "Partial Mode": "Simple",\n'
            '      "Parallel Aware": false,\n'
            '      "Async Capable": false,\n'
            '      "Plans": [\n'
            "        {\n"
            '          "Node Type": "Seq Scan",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Relation Name": "e",\n'
            '          "Alias": "e"\n'
            "        }\n"
            "      ]\n"
            "    }\n"
            "  }\n"
            "]"
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1108): a group key a WHERE constant fixes needs no sort.
    "a group key a where constant fixes is a group aggregate": (
        "RP-1165",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e where e.b = 'v1' group by e.b",
        [
            "GroupAggregate",
            "  Group Key: b",
            "  ->  Seq Scan on e",
            "        Filter: (b = 'v1'::text)",
        ],
    ),
    "a group key a where constant fixes is ordered without a sort": (
        "RP-1165",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e where e.b = 'v1' group by e.b "
        "order by e.b",
        [
            "GroupAggregate",
            "  Group Key: b",
            "  ->  Seq Scan on e",
            "        Filter: (b = 'v1'::text)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): a LEFT
    # JOIN an inner ON reduces to an inner one joins on its class.
    "a left join reduced to inner joins the chain on its class": (
        "RP-1061",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e left join k on e.a = k.a "
        "join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    # Fixed (RP-1059, in part; a private PostgreSQL 15.20 cluster,
    # 2026-11-30): VERBOSE drew the written chain, another plan than
    # EXPLAIN's. A pair's list is its lower relation's columns first.
    "explain verbose of a chain in the order the search picks": (
        "RP-1059:fixed",
        _VERBOSE_CHAIN,
        "explain (verbose, costs off) select t2.a, t1.b, t1.a from e t0 join h t1 on t0.a = t1.a "
        "join e t2 on t2.a = t0.a",
        [
            "Hash Join",
            "  Output: t2.a, t1.b, t1.a",
            "  Hash Cond: (t1.a = t0.a)",
            "  ->  Hash Join",
            "        Output: t1.b, t1.a, t2.a",
            "        Hash Cond: (t1.a = t2.a)",
            "        ->  Seq Scan on public.h t1",
            "              Output: t1.a, t1.b",
            "        ->  Hash",
            "              Output: t2.a",
            "              ->  Seq Scan on public.e t2",
            "                    Output: t2.a",
            "  ->  Hash",
            "        Output: t0.a",
            "        ->  Seq Scan on public.e t0",
            "              Output: t0.a",
        ],
    ),
    # The same, its pair a Merge Right Join: the index-ordered side its
    # physical target list, the sorted one its needed columns.
    "explain verbose of a chain over a merge right join": (
        "RP-1059:fixed",
        _VERBOSE_CHAIN,
        "explain (verbose, costs off) select t2.a, t2.b, t1.a from e t0 join s t1 on t0.a = t1.a "
        "left join k t2 on t1.a = t2.a",
        [
            "Hash Join",
            "  Output: t2.a, t2.b, t1.a",
            "  Hash Cond: (t0.a = t1.a)",
            "  ->  Seq Scan on public.e t0",
            "        Output: t0.a, t0.b",
            "  ->  Hash",
            "        Output: t1.a, t2.a, t2.b",
            "        ->  Merge Right Join",
            "              Output: t1.a, t2.a, t2.b",
            "              Merge Cond: (t2.a = t1.a)",
            "              ->  Index Scan using k_pkey on public.k t2",
            "                    Output: t2.a, t2.b",
            "              ->  Sort",
            "                    Output: t1.a",
            "                    Sort Key: t1.a",
            "                    ->  Seq Scan on public.s t1",
            "                          Output: t1.a",
        ],
    ),
    # Fixed (RP-966, in part; that cluster): a RIGHT JOIN in a chain.
    "explain verbose of a right join atop an inner pair": (
        "RP-966:fixed",
        _VERBOSE_CHAIN,
        "explain (verbose, costs off) select t2.b, t0.a, t2.a from h t0 join e t1 on t1.a = t0.a "
        "right join k t2 on t2.a = t0.a",
        [
            "Hash Right Join",
            "  Output: t2.b, t0.a, t2.a",
            "  Inner Unique: true",
            "  Hash Cond: (t0.a = t2.a)",
            "  ->  Hash Join",
            "        Output: t0.a",
            "        Hash Cond: (t0.a = t1.a)",
            "        ->  Seq Scan on public.h t0",
            "              Output: t0.a, t0.b",
            "        ->  Hash",
            "              Output: t1.a",
            "              ->  Seq Scan on public.e t1",
            "                    Output: t1.a",
            "  ->  Hash",
            "        Output: t2.b, t2.a",
            "        ->  Seq Scan on public.k t2",
            "              Output: t2.b, t2.a",
        ],
    ),
    # Fixed (RP-966, in part; that cluster): a WHERE reduces a FULL JOIN,
    # its relation's Filter, and the LEFT JOIN below it.
    "explain verbose of a full join a where reduces in a chain": (
        "RP-966:fixed",
        _VERBOSE_CHAIN,
        "explain (verbose, costs off) select t2.a, t2.b, t1.a from h t0 left join s t1 "
        "on t0.a = t1.a full join s t2 on t1.a = t2.a where t2.b <> 'v1'",
        [
            "Hash Right Join",
            "  Output: t2.a, t2.b, t1.a",
            "  Hash Cond: (t1.a = t2.a)",
            "  ->  Hash Join",
            "        Output: t1.a",
            "        Hash Cond: (t0.a = t1.a)",
            "        ->  Seq Scan on public.h t0",
            "              Output: t0.a, t0.b",
            "        ->  Hash",
            "              Output: t1.a",
            "              ->  Seq Scan on public.s t1",
            "                    Output: t1.a",
            "  ->  Hash",
            "        Output: t2.a, t2.b",
            "        ->  Seq Scan on public.s t2",
            "              Output: t2.a, t2.b",
            "              Filter: (t2.b <> 'v1'::text)",
        ],
    ),
    # Fixed (RP-966, in part; that cluster): a FULL JOIN below an inner
    # join whose ON is strict in one side.
    "explain verbose of a full join an inner join above reduces": (
        "RP-966:fixed",
        _VERBOSE_CHAIN,
        "explain (verbose, costs off) select t0.a from k t0 full join s t1 on t1.a = t0.a "
        "join e t2 on t0.a = t2.a",
        [
            "Hash Left Join",
            "  Output: t0.a",
            "  Hash Cond: (t0.a = t1.a)",
            "  ->  Hash Join",
            "        Output: t0.a",
            "        Inner Unique: true",
            "        Hash Cond: (t2.a = t0.a)",
            "        ->  Seq Scan on public.e t2",
            "              Output: t2.a, t2.b",
            "        ->  Hash",
            "              Output: t0.a",
            "              ->  Seq Scan on public.k t0",
            "                    Output: t0.a",
            "  ->  Hash",
            "        Output: t1.a",
            "        ->  Seq Scan on public.s t1",
            "              Output: t1.a",
        ],
    ),
    # Fixed (RP-966, in part; that cluster): a RIGHT JOIN of two tables.
    "explain verbose of a right join of two tables": (
        "RP-966:fixed",
        _VERBOSE_CHAIN,
        "explain (verbose, costs off) select t1.b, t0.b from h t0 right join s t1 on t0.a = t1.a",
        [
            "Hash Right Join",
            "  Output: t1.b, t0.b",
            "  Hash Cond: (t0.a = t1.a)",
            "  ->  Seq Scan on public.h t0",
            "        Output: t0.a, t0.b",
            "  ->  Hash",
            "        Output: t1.b, t1.a",
            "        ->  Seq Scan on public.s t1",
            "              Output: t1.b, t1.a",
        ],
    ),
    # Measured on that cluster: a WHERE the outer join's NULLs may pass is
    # the join's `Filter`, its column in the list below.
    "explain verbose of an outer join with a filter above it": (
        "RP-966",
        _VERBOSE_CHAIN,
        "explain (verbose, costs off) select t1.b, t0.a from e t0 left join h t1 on t0.a = t1.a "
        "where t1.b is null",
        [
            "Hash Right Join",
            "  Output: t1.b, t0.a",
            "  Hash Cond: (t1.a = t0.a)",
            "  Filter: (t1.b IS NULL)",
            "  ->  Seq Scan on public.h t1",
            "        Output: t1.a, t1.b",
            "  ->  Hash",
            "        Output: t0.a",
            "        ->  Seq Scan on public.e t0",
            "              Output: t0.a",
        ],
    ),
    # Measured on PostgreSQL 15.19 (2026-11-18): a WHERE comparing two
    # relations of a chain is a join's `Join Filter`, its columns in the
    # `Output` below it.
    "explain verbose of a three-way join with a join filter": (
        "RP-966",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b from e join k on e.a = k.a "
        "join e e2 on e2.a = e.a where e2.b <> k.b",
        [
            "Hash Join",
            "  Output: e.b, e2.b",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b",
            "  ->  Hash",
            "        Output: k.a, e2.b, e2.a",
            "        ->  Hash Join",
            "              Output: k.a, e2.b, e2.a",
            "              Inner Unique: true",
            "              Hash Cond: (e2.a = k.a)",
            "              Join Filter: (e2.b <> k.b)",
            "              ->  Seq Scan on public.e e2",
            "                    Output: e2.a, e2.b",
            "              ->  Hash",
            "                    Output: k.a, k.b",
            "                    ->  Seq Scan on public.k",
            "                          Output: k.a, k.b",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): a
    # relation filtered by the WHERE is the outermost of the chain. Drawn
    # so since the join order search priced analysed tables (2026-11-28,
    # RP-1059 (1)).
    "a filtered relation of a three-way join is joined first": (
        "RP-1059:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, e2.b from e join k on e.a = k.a "
        "join e e2 on e2.a = k.a where e2.b <> 'x'",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e2.a = e.a)",
            "        ->  Seq Scan on e e2",
            "              Filter: (b <> 'x'::text)",
            "        ->  Hash",
            "              ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): the
    # range-filtered `e` is hashed under `e2`, and `k` joined last through
    # its index.
    # The search weighs that nested loop since 2026-11-30 (RP-1059 (2)).
    "a range-filtered relation of a three-way join is joined first": (
        "RP-1059:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, e2.b from e join k on e.a = k.a "
        "join e e2 on e2.a = k.a where e.a < 5",
        [
            "Nested Loop",
            "  Join Filter: (e.a = k.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e2.a = e.a)",
            "        ->  Seq Scan on e e2",
            "        ->  Hash",
            "              ->  Seq Scan on e",
            "                    Filter: (a < 5)",
            "  ->  Index Only Scan using k_pkey on k",
            "        Index Cond: (a = e2.a)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-30, RP-1059
    # (2)): nested loops over a scan parameterized by the outer row, under
    # a Memoize or not, and over a whole table. The search weighed none.
    "a three-way join reads a memoized scan": (
        "RP-1059:fixed",
        _ANALYSED_PROBED,
        "explain (costs off) select x.b, z.b, z.c from k1000 x "
        "join h3000 y on y.a = x.b join i3000 z on z.a = x.b",
        [
            "Hash Join",
            "  Hash Cond: (x.b = y.a)",
            "  ->  Nested Loop",
            "        ->  Seq Scan on k1000 x",
            "        ->  Memoize",
            "              Cache Key: x.b",
            "              Cache Mode: logical",
            "              ->  Index Scan using i3000_pkey on i3000 z",
            "                    Index Cond: (a = x.b)",
            "  ->  Hash",
            "        ->  Seq Scan on h3000 y",
        ],
    ),
    "a three-way join probes an index only scan last": (
        "RP-1059:fixed",
        _ANALYSED_PROBED,
        "explain (costs off) select y.a, z.a from p20 x "
        "join h3000 y on y.a = x.b join k1000 z on z.a = y.b",
        [
            "Nested Loop",
            "  ->  Hash Join",
            "        Hash Cond: (y.a = x.b)",
            "        ->  Seq Scan on h3000 y",
            "        ->  Hash",
            "              ->  Seq Scan on p20 x",
            "  ->  Index Only Scan using k1000_pkey on k1000 z",
            "        Index Cond: (a = y.b)",
        ],
    ),
    "a three-way join probes a bitmap heap scan": (
        "RP-1059:fixed",
        _ANALYSED_PROBED,
        "explain (costs off) select x.c, z.b from s30 x right "
        "join i3000 y on y.b = x.a join s30 z on z.a = x.b where x.a < 2",
        [
            "Nested Loop",
            "  ->  Hash Join",
            "        Hash Cond: (z.a = x.b)",
            "        ->  Seq Scan on s30 z",
            "        ->  Hash",
            "              ->  Seq Scan on s30 x",
            "                    Filter: (a < 2)",
            "  ->  Bitmap Heap Scan on i3000 y",
            "        Recheck Cond: (b = x.a)",
            "        ->  Bitmap Index Scan on i3000_b",
            "              Index Cond: (b = x.a)",
        ],
    ),
    "a three-way join left joins a probed index": (
        "RP-1059:fixed",
        _ANALYSED_PROBED,
        "explain (costs off) select y.b, y.a, z.a from h3000 x "
        "join s30 y on y.b = x.a left join k1000 z on z.a = x.b where y.a < 2",
        [
            "Nested Loop Left Join",
            "  ->  Hash Join",
            "        Hash Cond: (x.a = y.b)",
            "        ->  Seq Scan on h3000 x",
            "        ->  Hash",
            "              ->  Seq Scan on s30 y",
            "                    Filter: (a < 2)",
            "  ->  Index Only Scan using k1000_pkey on k1000 z",
            "        Index Cond: (a = x.b)",
        ],
    ),
    "a three-way join rereads a whole table under a probed pair": (
        "RP-1059:fixed",
        _ANALYSED_PROBED,
        "explain (costs off) select x.b, y.b, y.c from k1000 x "
        "join s30 y on y.b = x.b join h3000 z on z.a = x.a where z.a < 2",
        [
            "Nested Loop",
            "  Join Filter: (x.b = y.b)",
            "  ->  Nested Loop",
            "        ->  Seq Scan on h3000 z",
            "              Filter: (a < 2)",
            "        ->  Index Scan using k1000_pkey on k1000 x",
            "              Index Cond: (a = z.a)",
            "  ->  Seq Scan on s30 y",
        ],
    ),
    "a three-way join probes a key another class member fixes": (
        "RP-1059:fixed",
        _ANALYSED_PROBED,
        "explain (costs off) select x.a, y.c, z.c from p20 x "
        "join i3000 y on y.b = x.a join k1000 z on z.a = y.b",
        [
            "Nested Loop",
            "  Join Filter: (x.a = y.b)",
            "  ->  Merge Join",
            "        Merge Cond: (z.a = x.a)",
            "        ->  Index Scan using k1000_pkey on k1000 z",
            "        ->  Sort",
            "              Sort Key: x.a",
            "              ->  Seq Scan on p20 x",
            "  ->  Index Scan using i3000_b on i3000 y",
            "        Index Cond: (b = z.a)",
        ],
    ),
    # Measured as above, still open: the pair's nested loop keeps the order
    # of its outer side's index on the top join's key, so the merge join
    # reads it unsorted. The search weighs no nested loop over an ordered
    # outer.
    "a three-way join merges a nested loop in its outer order": (
        "RP-1059",
        _ANALYSED_PROBED,
        "explain (costs off) select x.a, y.a from i3000 x "
        "join p20 y on y.a = x.b join s30 z on z.b = x.a",
        [
            "Merge Join",
            "  Merge Cond: (x.a = z.b)",
            "  ->  Nested Loop",
            "        ->  Index Scan using i3000_pkey on i3000 x",
            "        ->  Memoize",
            "              Cache Key: x.b",
            "              Cache Mode: logical",
            "              ->  Index Only Scan using p20_pkey on p20 y",
            "                    Index Cond: (a = x.b)",
            "  ->  Sort",
            "        Sort Key: z.b",
            "        ->  Seq Scan on s30 z",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-28, RP-1059
    # (1)): `k` merged with the thirty-row `s` reads `k`'s index only up
    # to `s`'s largest key (`mergejoinscansel`), which makes that pair the
    # cheapest. The search priced that merge from its fractions, and the
    # drawing declined a merge join; drawn so since 2026-11-28 (RP-1059
    # (3)), `k` index-only as it reads no column but its key.
    "a three-way join merges a pair whose key ranges differ": (
        "RP-1059:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select e.b, s.c from e join s on e.a = s.a join k on k.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Merge Join",
            "              Merge Cond: (k.a = s.a)",
            "              ->  Index Only Scan using k_pkey on k",
            "              ->  Sort",
            "                    Sort Key: s.a",
            "                    ->  Seq Scan on s",
        ],
    ),
    # Measured as above (RP-1059 (3)): the same merge with a column of
    # `k` read above the join is a plain Index Scan of `k`.
    "a three-way join merges a pair through an index scan": (
        "RP-1059:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select e.b, k.b from e join s on e.a = s.a join k on k.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Merge Join",
            "              Merge Cond: (k.a = s.a)",
            "              ->  Index Scan using k_pkey on k",
            "              ->  Sort",
            "                    Sort Key: s.a",
            "                    ->  Seq Scan on s",
        ],
    ),
    # Measured as above (RP-1059 (3)): the sorted side's WHERE is its
    # scan's Filter, under the Sort.
    "a three-way join merges a pair with a filtered sorted side": (
        "RP-1059:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select e.b, s.c from s join e on e.a = s.a "
        "join k on k.a = s.a where s.c <> 'x'",
        [
            "Hash Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Merge Join",
            "              Merge Cond: (k.a = s.a)",
            "              ->  Index Only Scan using k_pkey on k",
            "              ->  Sort",
            "                    Sort Key: s.a",
            "                    ->  Seq Scan on s",
            "                          Filter: (c <> 'x'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-28, RP-1059
    # (3)): over analysed tables of 20 and 3,000 rows the top join is a
    # merge join, `y` read through its index on `b` against a Sort of the
    # hash join of `z` and `x`. The search weighed it; the drawing declined
    # a merge join at the top of the chain until 2026-11-30.
    "a three-way join merges its top join over a hashed pair": (
        "RP-1059:fixed",
        _ANALYSED_TOP_MERGE,
        "explain (costs off) select x.c from p20 x join i3000 y on y.b = x.b "
        "join h3000 z on z.a = x.a",
        [
            "Merge Join",
            "  Merge Cond: (y.b = x.b)",
            "  ->  Index Only Scan using i3000_b on i3000 y",
            "  ->  Sort",
            "        Sort Key: x.b",
            "        ->  Hash Join",
            "              Hash Cond: (z.a = x.a)",
            "              ->  Seq Scan on h3000 z",
            "              ->  Hash",
            "                    ->  Seq Scan on p20 x",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-30, RP-1059
    # (3)). The pair's own merge join is in the top one's key order: no
    # Sort over it.
    "a three-way join merges its top join over a merged pair in order": (
        "RP-1059:fixed",
        _ANALYSED_CHAIN,
        "explain (costs off) select z.b from i3000 x right join k1000 y on y.a "
        "= x.b join s30 z on x.b = z.b",
        [
            "Merge Join",
            "  Merge Cond: (y.a = z.b)",
            "  ->  Merge Join",
            "        Merge Cond: (x.b = y.a)",
            "        ->  Index Only Scan using i3000_b on i3000 x",
            "        ->  Index Only Scan using k1000_pkey on k1000 y",
            "  ->  Sort",
            "        Sort Key: z.b",
            "        ->  Seq Scan on s30 z",
        ],
    ),
    # Measured as above. A merge join supports no mark and restore, so as
    # an inner read in order it is under a Materialize
    # (`ExecSupportsMarkRestore`).
    "a three-way join materialises a merged pair it reads in order": (
        "RP-1059:fixed",
        _ANALYSED_CHAIN,
        "explain (costs off) select z.b from s30 x join i3000 y on y.b = x.b "
        "join s30 z on x.b = z.b",
        [
            "Merge Join",
            "  Merge Cond: (z.b = y.b)",
            "  ->  Sort",
            "        Sort Key: z.b",
            "        ->  Seq Scan on s30 z",
            "  ->  Materialize",
            "        ->  Merge Join",
            "              Merge Cond: (y.b = x.b)",
            "              ->  Index Only Scan using i3000_b on i3000 y",
            "              ->  Sort",
            "                    Sort Key: x.b",
            "                    ->  Seq Scan on s30 x",
        ],
    ),
    # Measured as above. The search ran the pair as its cheapest path, a
    # hash join, under a Merge Right Join that reads it unsorted.
    "a three-way join's merge right join reads its pair in order": (
        "RP-1059:fixed",
        _ANALYSED_CHAIN,
        "explain (costs off) select x.c from p20 x join i3000 y on y.b = x.a "
        "right join s30 z on z.b = x.a",
        [
            "Merge Right Join",
            "  Merge Cond: (x.a = z.b)",
            "  ->  Merge Join",
            "        Merge Cond: (y.b = x.a)",
            "        ->  Index Only Scan using i3000_b on i3000 y",
            "        ->  Sort",
            "              Sort Key: x.a",
            "              ->  Seq Scan on p20 x",
            "  ->  Sort",
            "        Sort Key: z.b",
            "        ->  Seq Scan on s30 z",
        ],
    ),
    # Measured as above. The Sort's key is the first column of the pair's
    # target list in the class, not the one the Merge Cond reads
    # (`prepare_sort_from_pathkeys`).
    "a three-way join's sorted pair prints its target list's first key": (
        "RP-1059:fixed",
        _ANALYSED_CHAIN,
        "explain (costs off) select x.c from s30 x join p20 y on y.b = x.a "
        "join n300 z on z.a = x.a where x.b > 2",
        [
            "Merge Join",
            "  Merge Cond: (z.a = y.b)",
            "  ->  Index Only Scan using n300_a on n300 z",
            "  ->  Sort",
            "        Sort Key: x.a",
            "        ->  Hash Join",
            "              Hash Cond: (y.b = x.a)",
            "              ->  Seq Scan on p20 y",
            "              ->  Hash",
            "                    ->  Seq Scan on s30 x",
            "                          Filter: (b > 2)",
        ],
    ),
    # Measured as above. The WHERE reads no column of the index: it is the
    # index scan's Filter.
    "a three-way join merges a filtered side read through its index": (
        "RP-1059:fixed",
        _ANALYSED_CHAIN,
        "explain (costs off) select z.a from i3000 x join n300 y on y.b = x.a "
        "join s30 z on z.a = x.a where x.c <> 'c1'",
        [
            "Hash Join",
            "  Hash Cond: (y.b = x.a)",
            "  ->  Seq Scan on n300 y",
            "  ->  Hash",
            "        ->  Merge Join",
            "              Merge Cond: (x.a = z.a)",
            "              ->  Index Scan using i3000_pkey on i3000 x",
            "                    Filter: (c <> 'c1'::text)",
            "              ->  Sort",
            "                    Sort Key: z.a",
            "                    ->  Seq Scan on s30 z",
        ],
    ),
    # Measured as above. The WHERE bounds the key the index-only scan is
    # read in the order of.
    "a three-way join merges an index-only side on its index cond": (
        "RP-1059:fixed",
        _ANALYSED_CHAIN,
        "explain (costs off) select z.b from s30 x left join i3000 y on y.b = "
        "x.a join p20 z on z.b = y.b where y.b > 2",
        [
            "Merge Join",
            "  Merge Cond: (y.b = z.b)",
            "  ->  Merge Join",
            "        Merge Cond: (y.b = x.a)",
            "        ->  Index Only Scan using i3000_b on i3000 y",
            "              Index Cond: (b > 2)",
            "        ->  Sort",
            "              Sort Key: x.a",
            "              ->  Seq Scan on s30 x",
            "  ->  Sort",
            "        Sort Key: z.b",
            "        ->  Seq Scan on p20 z",
        ],
    ),
    # Measured as above. `x`'s WHERE names an indexed column, but its
    # sequential scan is cheaper; the chain drew the index scan.
    "a three-way join draws the scan its search priced": (
        "RP-1059:fixed",
        _ANALYSED_CHAIN,
        "explain (costs off) select z.c, y.c from n300 x right join n300 y on "
        "y.b = x.a join i3000 z on y.a = z.a where x.a < 200",
        [
            "Merge Join",
            "  Merge Cond: (z.a = y.a)",
            "  ->  Index Scan using i3000_pkey on i3000 z",
            "  ->  Sort",
            "        Sort Key: y.a",
            "        ->  Hash Join",
            "              Hash Cond: (y.b = x.a)",
            "              ->  Seq Scan on n300 y",
            "              ->  Hash",
            "                    ->  Seq Scan on n300 x",
            "                          Filter: (a < 200)",
        ],
    ),
    # Measured as above, the tables never analysed: their indexes were not
    # named, and the chain was drawn as written.
    "a three-way join merges never analysed tables through their indexes": (
        "RP-1059:fixed",
        _UNANALYSED_CHAIN,
        "explain (costs off) select x.c from s30 x left join i3000 y on y.b = x.a "
        "join n300 z on y.b = z.a",
        [
            "Merge Join",
            "  Merge Cond: (y.b = x.a)",
            "  ->  Index Only Scan using i3000_b on i3000 y",
            "  ->  Materialize",
            "        ->  Merge Join",
            "              Merge Cond: (z.a = x.a)",
            "              ->  Index Only Scan using n300_a on n300 z",
            "              ->  Sort",
            "                    Sort Key: x.a",
            "                    ->  Seq Scan on s30 x",
        ],
    ),
    # Measured as above. Nothing above the left join reads its order
    # (`truncate_useless_pathkeys`), so its two merge joins compete on cost
    # alone; a Merge Right Join is in no order (`build_join_pathkeys`).
    "a three-way join drops a pair's order nothing above it reads": (
        "RP-1059:fixed",
        _UNANALYSED_CHAIN + _UNANALYSED_H3000,
        "explain (costs off) select x.b, y.b from h3000 x "
        "left join p20 y on y.b = x.a join h3000 z on x.b = z.b",
        [
            "Merge Join",
            "  Merge Cond: (z.b = x.b)",
            "  ->  Sort",
            "        Sort Key: z.b",
            "        ->  Seq Scan on h3000 z",
            "  ->  Sort",
            "        Sort Key: x.b",
            "        ->  Merge Right Join",
            "              Merge Cond: (y.b = x.a)",
            "              ->  Sort",
            "                    Sort Key: y.b",
            "                    ->  Seq Scan on p20 y",
            "              ->  Sort",
            "                    Sort Key: x.a",
            "                    ->  Seq Scan on h3000 x",
        ],
    ),
    # Measured as above (RP-1486, fixed): the removed join's clause read
    # `x.b`, which stays in `x`'s target list, so its scan is not index-only;
    # it printed as an Index Only Scan.
    "a merge join beside a removed join reads a plain index scan": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain (costs off) select x.a from k1000 x right join p20 y on y.a = x.a "
        "left join p20 z on z.a = x.b",
        [
            "Merge Right Join",
            "  Merge Cond: (x.a = y.a)",
            "  ->  Index Scan using k1000_pkey on k1000 x",
            "  ->  Sort",
            "        Sort Key: y.a",
            "        ->  Seq Scan on p20 y",
        ],
    ),
    # Measured as above (RP-1486): what a removed join's ON read of its outer
    # side stays in that relation's target list (`remove_rel_from_query`), so
    # its scan is as wide as it makes it and index-only only where the index
    # holds it. No join above carries it. A join to one row leaves nothing
    # (`remove_useless_result_rtes`).
    "a removed join's outer column widens a hashed side": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x join i3000 y on y.a = x.a left join p20 z on z.a = x.b",
        [
            "Hash Join  (cost=28.50..83.39 rows=1000 width=4)",
            "  Hash Cond: (y.a = x.a)",
            "  ->  Seq Scan on i3000 y  (cost=0.00..47.00 rows=3000 width=4)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on k1000 x  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "two removed joins' outer columns widen both sides": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x join i3000 y on y.a = x.a left join p20 z on "
        "z.a = x.b left join p20 w on w.a = y.b",
        [
            "Hash Join  (cost=28.50..83.39 rows=1000 width=4)",
            "  Hash Cond: (y.a = x.a)",
            "  ->  Seq Scan on i3000 y  (cost=0.00..47.00 rows=3000 width=8)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on k1000 x  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "a removed join's outer columns widen a merge join's sides": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x join p20 y on y.a = x.a left join p20 z on z.a "
        "= x.b + y.b",
        [
            "Merge Join  (cost=1.91..3.14 rows=20 width=4)",
            "  Merge Cond: (x.a = y.a)",
            "  ->  Index Scan using k1000_pkey on k1000 x  (cost=0.28..44.27 rows=1000 width=8)",
            "  ->  Sort  (cost=1.63..1.68 rows=20 width=8)",
            "        Sort Key: y.a",
            "        ->  Seq Scan on p20 y  (cost=0.00..1.20 rows=20 width=8)",
        ],
    ),
    "a removed join's on over its outer side alone is still read": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x join p20 y on y.a = x.a left join p20 z on z.a "
        "= x.a and x.c = 'c1'",
        [
            "Merge Join  (cost=1.91..3.14 rows=20 width=4)",
            "  Merge Cond: (x.a = y.a)",
            "  ->  Index Scan using k1000_pkey on k1000 x  (cost=0.28..44.27 rows=1000 width=7)",
            "  ->  Sort  (cost=1.63..1.68 rows=20 width=4)",
            "        Sort Key: y.a",
            "        ->  Seq Scan on p20 y  (cost=0.00..1.20 rows=20 width=4)",
        ],
    ),
    "a removed join's outer column beside a filtered hash side": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.b from n300 x join s30 y on y.b = x.b left join p20 z on z.a = "
        "x.a where y.a < 9",
        [
            "Hash Join  (cost=1.46..9.06 rows=35 width=4)",
            "  Hash Cond: (x.b = y.b)",
            "  ->  Seq Scan on n300 x  (cost=0.00..5.00 rows=300 width=8)",
            "  ->  Hash  (cost=1.38..1.38 rows=7 width=4)",
            "        ->  Seq Scan on s30 y  (cost=0.00..1.38 rows=7 width=4)",
            "              Filter: (a < 9)",
        ],
    ),
    "a removed join's outer column beside a class constant": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x join p20 y on y.a = x.a left join p20 z on z.a "
        "= x.b where y.a = 3",
        [
            "Nested Loop  (cost=0.28..9.55 rows=1 width=4)",
            "  ->  Index Scan using k1000_pkey on k1000 x  (cost=0.28..8.29 rows=1 width=8)",
            "        Index Cond: (a = 3)",
            "  ->  Seq Scan on p20 y  (cost=0.00..1.25 rows=1 width=4)",
            "        Filter: (a = 3)",
        ],
    ),
    "a removed join's outer column under a non-equality join": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from s30 x join s30 y on x.a < y.a left join p20 z on z.a = x.b",
        [
            "Nested Loop  (cost=0.00..16.18 rows=300 width=4)",
            "  Join Filter: (x.a < y.a)",
            "  ->  Seq Scan on s30 x  (cost=0.00..1.30 rows=30 width=8)",
            "  ->  Materialize  (cost=0.00..1.45 rows=30 width=4)",
            "        ->  Seq Scan on s30 y  (cost=0.00..1.30 rows=30 width=4)",
        ],
    ),
    "a removed join's outer column under a cross join": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from s30 x cross join s30 y left join p20 z on z.a = x.b",
        [
            "Nested Loop  (cost=0.00..13.93 rows=900 width=4)",
            "  ->  Seq Scan on s30 x  (cost=0.00..1.30 rows=30 width=8)",
            "  ->  Materialize  (cost=0.00..1.45 rows=30 width=0)",
            "        ->  Seq Scan on s30 y  (cost=0.00..1.30 rows=30 width=0)",
        ],
    ),
    "a removed join's outer column in a three-way chain": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain (costs off) select x.a from k1000 x join p20 y on y.a = x.a join s30 w "
        "on w.a = x.a left join p20 z on z.a = x.b",
        [
            "Merge Join",
            "  Merge Cond: (x.a = y.a)",
            "  ->  Merge Join",
            "        Merge Cond: (x.a = w.a)",
            "        ->  Index Scan using k1000_pkey on k1000 x",
            "        ->  Sort",
            "              Sort Key: w.a",
            "              ->  Seq Scan on s30 w",
            "  ->  Sort",
            "        Sort Key: y.a",
            "        ->  Seq Scan on p20 y",
        ],
    ),
    "a removed join's outer column makes a range a plain index scan": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x left join p20 z on z.a = x.b where x.a < 20",
        [
            "Index Scan using k1000_pkey on k1000 x  (cost=0.28..8.61 rows=19 width=4)",
            "  Index Cond: (a < 20)",
        ],
    ),
    "a removed join's outer column makes an ordered scan a plain index scan": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x left join p20 z on z.a = x.b order by x.a limit 5",
        [
            "Limit  (cost=0.28..0.49 rows=5 width=4)",
            "  ->  Index Scan using k1000_pkey on k1000 x  (cost=0.28..44.27 rows=1000 width=4)",
        ],
    ),
    "a removed join's outer column under an aggregate": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select count(*) from k1000 x left join p20 z on z.a = x.b where x.a < 20",
        [
            "Aggregate  (cost=8.65..8.66 rows=1 width=8)",
            "  ->  Index Scan using k1000_pkey on k1000 x  (cost=0.28..8.61 rows=19 width=0)",
            "        Index Cond: (a < 20)",
        ],
    ),
    "a removed join's outer column with no alias": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select k1000.a from k1000 left join p20 on p20.a = k1000.b where k1000.a < 20",
        [
            "Index Scan using k1000_pkey on k1000  (cost=0.28..8.61 rows=19 width=4)",
            "  Index Cond: (a < 20)",
        ],
    ),
    "a removed join's using column is read": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x left join (select a as b from p20) z using (b) "
        "where x.a < 20",
        [
            "Index Scan using k1000_pkey on k1000 x  (cost=0.28..8.61 rows=19 width=4)",
            "  Index Cond: (a < 20)",
        ],
    ),
    "a removed join's bare outer column is read": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x left join (select a as za from p20) z on za = b "
        "where x.a < 20",
        [
            "Index Scan using k1000_pkey on k1000 x  (cost=0.28..8.61 rows=19 width=4)",
            "  Index Cond: (a < 20)",
        ],
    ),
    "a removed join reading the index's column leaves an index-only scan": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x left join p20 z on z.a = x.a where x.a < 20",
        [
            "Index Only Scan using k1000_pkey on k1000 x  (cost=0.28..8.61 rows=19 width=4)",
            "  Index Cond: (a < 20)",
        ],
    ),
    "a join removed to one row leaves an index-only scan": (
        "RP-1486",
        _ANALYSED_CHAIN,
        "explain select x.a from k1000 x left join (select 1 q) z on x.b = 1 where x.a < 20",
        [
            "Index Only Scan using k1000_pkey on k1000 x  (cost=0.28..8.61 rows=19 width=4)",
            "  Index Cond: (a < 20)",
        ],
    ),
    # Measured as above, found while working RP-1486.
    "a left join a removed join's on ties to a third table is kept": (
        "RP-1540",
        _ANALYSED_CHAIN,
        "explain (costs off) select y.c from s30 y left join p20 x on x.a = y.a join s30 "
        "w on w.a = y.b left join p20 z on z.a = w.b and z.b = x.b",
        [
            "Hash Join",
            "  Hash Cond: (y.b = w.a)",
            "  ->  Hash Left Join",
            "        Hash Cond: (y.a = x.a)",
            "        ->  Seq Scan on s30 y",
            "        ->  Hash",
            "              ->  Seq Scan on p20 x",
            "  ->  Hash",
            "        ->  Seq Scan on s30 w",
        ],
    ),
    "a left join to a catalog nothing reads is removed": (
        "RP-1541",
        _ANALYSED_CHAIN,
        "explain (costs off) select c.relname from pg_class c left join pg_namespace n "
        "on n.oid = c.relnamespace",
        [
            "Seq Scan on pg_class c",
        ],
    ),
    "a distinct of a bare column is a hashaggregate": (
        "RP-1542",
        _ANALYSED_CHAIN,
        "explain select distinct b from s30",
        [
            "HashAggregate  (cost=1.38..1.48 rows=10 width=4)",
            "  Group Key: b",
            "  ->  Seq Scan on s30  (cost=0.00..1.30 rows=30 width=4)",
        ],
    ),
    "a group by over an indexed table is priced": (
        "RP-1543",
        _ANALYSED_CHAIN,
        "explain select b, count(*) from k1000 group by b",
        [
            "HashAggregate  (cost=21.00..21.40 rows=40 width=12)",
            "  Group Key: b",
            "  ->  Seq Scan on k1000  (cost=0.00..16.00 rows=1000 width=4)",
        ],
    ),
    "a descending limit over a range reads the index backward": (
        "RP-1544",
        _ANALYSED_CHAIN,
        "explain select a from k1000 where a < 20 order by a desc limit 3",
        [
            "Limit  (cost=0.28..1.59 rows=3 width=4)",
            (
                "  ->  Index Only Scan Backward using k1000_pkey on k1000  (cost=0.28..8.61 "
                "rows=19 width=4)"
            ),
            "        Index Cond: (a < 20)",
        ],
    ),
    "a range beside an expression filter reads the index": (
        "RP-1545",
        _ANALYSED_CHAIN,
        "explain select a from k1000 where a < 20 and length(c) > 1",
        [
            "Index Scan using k1000_pkey on k1000  (cost=0.28..8.70 rows=6 width=4)",
            "  Index Cond: (a < 20)",
            "  Filter: (length(c) > 1)",
        ],
    ),
    # Measured as above (RP-1299, fixed): a merge join's side read through
    # its index reads no column the index lacks, and is index-only; it
    # printed as a plain Index Scan.
    "a two-table merge join reads an index-only side": (
        "RP-1299:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select k.a, s.c from k join s on k.a = s.a",
        [
            "Merge Join",
            "  Merge Cond: (k.a = s.a)",
            "  ->  Index Only Scan using k_pkey on k",
            "  ->  Sort",
            "        Sort Key: s.a",
            "        ->  Seq Scan on s",
        ],
    ),
    # Measured as above: a chain joined on a column with an MCV list
    # (`b`, ten values) joins `e e2` and `k` first. The search has sized
    # each join with `eqjoinsel_inner` over the keys' MCV lists since
    # 2026-11-28 (RP-1059), and draws this order.
    "a three-way join on a key with common values is joined in the searched order": (
        "RP-1059:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, e2.b from e join k on e.b = k.b join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Hash Join",
            "        Hash Cond: (e2.a = k.a)",
            "        ->  Seq Scan on e e2",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (2026-11-25): over
    # tables never analysed the three-way chain is drawn in the plan the
    # join order search picks, the filtered `e e2` hashed against `k` and
    # that pair hashed under `e`, each join on its class's derived clause.
    "a three-way join never analysed is drawn in the searched order": (
        "RP-1059:fixed",
        _NEVER_ANALYSED,
        "explain (costs off) select e.b, e2.b from e join k on e.a = k.a "
        "join e e2 on e2.a = k.a where e2.b <> 'x'",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e2.a = k.a)",
            "              ->  Seq Scan on e e2",
            "                    Filter: (b <> 'x'::text)",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
        ],
    ),
    # Measured likewise: with no key two clauses share, each join prints
    # its own ON, the second ON's pair joined first.
    "a three-way chain never analysed joins its second pair first": (
        "RP-1059:fixed",
        _NEVER_ANALYSED,
        "explain (costs off) select e.b, e2.b from e join k on e.b = k.b "
        "join e e2 on e2.a = k.a where e2.a < 5",
        [
            "Hash Join",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e2.a = k.a)",
            "              ->  Seq Scan on e e2",
            "                    Filter: (a < 5)",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
        ],
    ),
    # Measured likewise: the ONs written `k.a = ...` put `k.a` first in the
    # class, so a pair holding `k` is hashed on its unique key, and the
    # cheaper plan hashes `e join k` under `e e2`.
    "a three-way join hashes a pair on its class's first member": (
        "RP-1059:fixed",
        _NEVER_ANALYSED,
        "explain (costs off) select * from e join k on k.a = e.a join e e2 on k.a = e2.a",
        [
            "Hash Join",
            "  Hash Cond: (e2.a = k.a)",
            "  ->  Seq Scan on e e2",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): the WHERE
    # constant joined the ON's equivalence class, as in the comma join
    # RP-977 fixed, and each inner index scan took it as its Index Cond
    # (RP-1065, fixed).
    "an explicit join's class constant is the inner index's cond": (
        "RP-1065:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a three-way explicit join's class constant is each inner index's cond": (
        "RP-1065:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a "
        "join k k2 on k2.a = e.a where e.a = 3",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1065, fixed): the
    # constant comes from the WHERE's equality on the ON key, never from
    # another conjunct of that side (once printed `Index Cond: (a =
    # 'v3'::text)` on `e`'s side), and an inner read through its index
    # gives its Index Cond's constant to the other side.
    "a class constant beside another conjunct of the fixing side": (
        "RP-1065:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a "
        "where k.b = 'v3' and k.a = 3",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
            "        Filter: (b = 'v3'::text)",
        ],
    ),
    # Measured likewise: an inner reading only its key is read index-only.
    "an explicit join's class constant on an index-only inner": (
        "RP-1065:fixed",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=3)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-26, RP-966,
    # fixed): VERBOSE over the Nested Loop a class constant leaves, each
    # scan its physical target list and its quals prefixed, the class's
    # equality on each key.
    "explain verbose of a join a class constant fixes": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e join k on e.a = k.a "
        "where e.a = 3 and e.b <> 'x'",
        [
            "Nested Loop",
            "  Output: e.b, k.b",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b",
            "        Filter: ((e.b <> 'x'::text) AND (e.a = 3))",
            "  ->  Index Scan using k_pkey on public.k",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = 3)",
        ],
    ),
    # Measured likewise: an Index Only Scan returns its index's column, and
    # the costs are the plain plan's.
    "explain verbose of a class constant join over an index only scan": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select e.b from e join k on e.a = k.a where k.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=3)",
            "  Output: e.b",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=1 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a = 3)",
            "  ->  Index Only Scan using k_pkey on public.k  (cost=0.28..8.29 rows=1 width=4)",
            "        Output: k.a",
            "        Index Cond: (k.a = 3)",
        ],
    ),
    # Measured likewise: a chain's join keeps a column only while an ON
    # clause reading it reaches outside the join -- `e.a` for `k2.a =
    # e.a`, never `k.a` -- as `generate_base_implied_equalities_const`
    # adds no Vars of its own.
    "explain verbose of a three-way join a class constant fixes": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e join k on e.a = k.a "
        "join k k2 on k2.a = e.a where e.a = 3",
        [
            "Nested Loop",
            "  Output: e.b, k.b",
            "  ->  Nested Loop",
            "        Output: e.b, e.a, k.b",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "              Filter: (e.a = 3)",
            "        ->  Index Scan using k_pkey on public.k",
            "              Output: k.a, k.b",
            "              Index Cond: (k.a = 3)",
            "  ->  Index Only Scan using k_pkey on public.k k2",
            "        Output: k2.a",
            "        Index Cond: (k2.a = 3)",
        ],
    ),
    "explain verbose of a four-way join a class constant fixes": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, e2.b from e join k on e.a = k.a "
        "join e e2 on e2.a = k.a join k k3 on k3.a = e2.a where e.a = 7",
        [
            "Nested Loop",
            "  Output: e.b, e2.b",
            "  ->  Nested Loop",
            "        Output: e.b, e2.b, e2.a",
            "        ->  Nested Loop",
            "              Output: e.b, k.a",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b",
            "                    Filter: (e.a = 7)",
            "              ->  Index Only Scan using k_pkey on public.k",
            "                    Output: k.a",
            "                    Index Cond: (k.a = 7)",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.a, e2.b",
            "              Filter: (e2.a = 7)",
            "  ->  Index Only Scan using k_pkey on public.k k3",
            "        Output: k3.a",
            "        Index Cond: (k3.a = 7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-26, found
    # while working RP-966): a constant on the left of its equality joins
    # the class too, every member's equality rebuilt `member = constant`.
    "a class constant on the left of its equality is the class's": (
        "RP-1137",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where 3 = e.a",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise (RP-1137): the class's other key fixed from the
    # left, the class equality placed after the scan's other quals, a
    # LEFT join's outer key (a class of two, its clause kept as written),
    # an index clause commuted to put its key on the left while a bitmap
    # scan rechecks it as written, and VERBOSE's loop and chain.
    "a class constant on the left of the inner key's equality": (
        "RP-1137",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where 3 = k.a",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class constant on the left goes after the scan's other quals": (
        "RP-1137",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a "
        "where 3 = e.a and e.b <> 'x'",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((b <> 'x'::text) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's outer key fixed from the left keeps its clause": (
        "RP-1137",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where 3 = e.a",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (3 = a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a constant on the left of a scan's class equality": (
        "RP-1137",
        _ANALYSED,
        "explain (costs off) select * from e where 3 = a and b <> 'x'",
        [
            "Seq Scan on e",
            "  Filter: ((b <> 'x'::text) AND (3 = a))",
        ],
    ),
    "an index clause written with its constant on the left": (
        "RP-1137",
        _ANALYSED,
        "explain (costs off) select * from k where 3 > a",
        [
            "Index Scan using k_pkey on k",
            "  Index Cond: (a < 3)",
        ],
    ),
    "a bitmap arm's clause with its constant on the left": (
        "RP-1137",
        _ANALYSED,
        "explain (costs off) select * from k where 3 = a or a = 5",
        [
            "Bitmap Heap Scan on k",
            "  Recheck Cond: ((3 = a) OR (a = 5))",
            "  ->  BitmapOr",
            "        ->  Bitmap Index Scan on k_pkey",
            "              Index Cond: (a = 3)",
            "        ->  Bitmap Index Scan on k_pkey",
            "              Index Cond: (a = 5)",
        ],
    ),
    "explain verbose of a class constant on the left": (
        "RP-1137",
        _ANALYSED,
        "explain (costs off, verbose) select e.b, k.b from e join k on e.a = k.a where 3 = e.a",
        [
            "Nested Loop",
            "  Output: e.b, k.b",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b",
            "        Filter: (e.a = 3)",
            "  ->  Index Scan using k_pkey on public.k",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = 3)",
        ],
    ),
    "explain verbose of a chain's class constant on the left": (
        "RP-1137",
        _ANALYSED,
        "explain (costs off, verbose) select e.b from e join k on e.a = k.a "
        "join e e2 on e2.a = k.a where 3 = e.a",
        [
            "Nested Loop",
            "  Output: e.b",
            "  ->  Nested Loop",
            "        Output: e.b, k.a",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "              Filter: (e.a = 3)",
            "        ->  Index Only Scan using k_pkey on public.k",
            "              Output: k.a",
            "              Index Cond: (k.a = 3)",
            "  ->  Seq Scan on public.e e2",
            "        Output: e2.a, e2.b",
            "        Filter: (e2.a = 3)",
        ],
    ),
    # Measured likewise: an ORDER BY and LIMIT, or a second ON equality,
    # kept the Nested Loop a class constant leaves (fixed).
    "a class constant join under a limit is a nested loop": (
        "RP-1138",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a "
        "where e.a = 3 order by e.b limit 2",
        [
            "Limit",
            "  ->  Sort",
            "        Sort Key: e.b",
            "        ->  Nested Loop",
            "              ->  Seq Scan on e",
            "                    Filter: (a = 3)",
            "              ->  Index Scan using k_pkey on k",
            "                    Index Cond: (a = 3)",
        ],
    ),
    "a class constant join beside a second on equality is a nested loop": (
        "RP-1138",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a "
        "and e.b = k.b where e.a = 3",
        [
            "Nested Loop",
            "  Join Filter: (e.b = k.b)",
            "  ->  Seq Scan on e",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise on a private PostgreSQL 15.20 cluster: what RP-1138
    # left of a class-constant join -- a further equality that wins a hash
    # join, orders the join, or holds a constant of its own, an Aggregate
    # over one, and a LEFT join's ORDER BY under a LIMIT
    # (fixed).
    "a class constant join whose further equality hashes": (
        "RP-1320:fixed",
        [
            "create table d1 (a int, b int)",
            "insert into d1 select g % 2, g from generate_series(1, 1000) g",
            "create table d2 (a int, b int)",
            "insert into d2 select g % 2, g from generate_series(1, 1000) g",
            "analyze d1",
            "analyze d2",
        ],
        "explain (costs off) select d1.b from d1 join d2 on d1.a = d2.a "
        "and d1.b = d2.b where d1.a = 1",
        [
            "Hash Join",
            "  Hash Cond: (d1.b = d2.b)",
            "  ->  Seq Scan on d1",
            "        Filter: (a = 1)",
            "  ->  Hash",
            "        ->  Seq Scan on d2",
            "              Filter: (a = 1)",
        ],
    ),
    "a class constant join sorted by its further equality's key": (
        "RP-1320:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a "
        "and e.b = k.b where e.a = 3 order by e.b",
        [
            "Sort",
            "  Sort Key: e.b",
            "  ->  Nested Loop",
            "        Join Filter: (e.b = k.b)",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a class constant join whose further equality holds a constant": (
        "RP-1320:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a "
        "and e.b = k.b where e.a = 3 and k.b = 'v3'",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (b = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
            "        Filter: (b = 'v3'::text)",
        ],
    ),
    "an aggregate over a class constant join with a further equality": (
        "RP-1320:fixed",
        _ANALYSED,
        "explain (costs off) select count(*) from e join k on e.a = k.a "
        "and e.b = k.b where e.a = 3",
        [
            "Aggregate",
            "  ->  Nested Loop",
            "        Join Filter: (e.b = k.b)",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a class constant left join sorted under a limit": (
        "RP-1320:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e left join k on e.a = k.a "
        "where e.a = 3 order by e.b limit 5",
        [
            "Limit",
            "  ->  Sort",
            "        Sort Key: e.b",
            "        ->  Nested Loop Left Join",
            "              Join Filter: (e.a = k.a)",
            "              ->  Seq Scan on e",
            "                    Filter: (a = 3)",
            "              ->  Index Scan using k_pkey on k",
            "                    Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise on a private PostgreSQL 15.20 cluster: RP-1320's
    # class-constant joins, what is fixed and what is left open.
    "a class constant join's hash join is priced and swapped": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select d1.b, d2.b from d1 join d2 on d1.a = d2.a and d1.b = d2.b "
        "where d1.a = 1 and d1.b < 100",
        [
            "Hash Join  (cost=20.62..40.25 rows=25 width=8)",
            "  Hash Cond: (d2.b = d1.b)",
            "  ->  Seq Scan on d2  (cost=0.00..17.50 rows=500 width=8)",
            "        Filter: (a = 1)",
            "  ->  Hash  (cost=20.00..20.00 rows=50 width=8)",
            "        ->  Seq Scan on d1  (cost=0.00..20.00 rows=50 width=8)",
            "              Filter: ((b < 100) AND (a = 1))",
        ],
    ),
    "a class constant written second in the on hashes on the first": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select d1.b from d1 join d2 on d2.b = d1.b and d1.a = d2.a where d1.a = 1",
        [
            "Hash Join  (cost=23.75..45.62 rows=250 width=4)",
            "  Hash Cond: (d1.b = d2.b)",
            "  ->  Seq Scan on d1  (cost=0.00..17.50 rows=500 width=8)",
            "        Filter: (a = 1)",
            "  ->  Hash  (cost=17.50..17.50 rows=500 width=8)",
            "        ->  Seq Scan on d2  (cost=0.00..17.50 rows=500 width=8)",
            "              Filter: (a = 1)",
        ],
    ),
    "a class constant join hashes on two further equalities": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select e5.c from e5 join k5 on e5.a = k5.a and e5.b = k5.b and "
        "e5.c = k5.c where e5.a = 3",
        [
            "Hash Join  (cost=18.65..37.46 rows=1 width=4)",
            "  Hash Cond: ((e5.b = k5.b) AND (e5.c = k5.c))",
            "  ->  Seq Scan on e5  (cost=0.00..18.50 rows=10 width=11)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=18.50..18.50 rows=10 width=11)",
            "        ->  Seq Scan on k5  (cost=0.00..18.50 rows=10 width=11)",
            "              Filter: (a = 3)",
        ],
    ),
    "two class constants on one side filter the other": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select e.b, k.b from e join k on e.b = k.b and e.a = k.a where k.a "
        "= 3 and k.b = 'v3'",
        [
            "Nested Loop  (cost=0.28..28.30 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((b = 'v3'::text) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "        Filter: (b = 'v3'::text)",
        ],
    ),
    "three class constants leave no join clause": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select e5.c from e5 join k5 on e5.a = k5.a and e5.b = k5.b and "
        "e5.c = k5.c where e5.a = 3 and k5.b = 'v3' and e5.c = 4",
        [
            "Nested Loop  (cost=0.00..47.01 rows=1 width=4)",
            "  ->  Seq Scan on e5  (cost=0.00..23.50 rows=1 width=11)",
            "        Filter: ((a = 3) AND (b = 'v3'::text) AND (c = 4))",
            "  ->  Seq Scan on k5  (cost=0.00..23.50 rows=1 width=11)",
            "        Filter: ((a = 3) AND (b = 'v3'::text) AND (c = 4))",
        ],
    ),
    "an aggregate over a class constant hash join is priced": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select count(*) from d1 join d2 on d1.a = d2.a and d1.b = d2.b where d1.a = 1",
        [
            "Aggregate  (cost=46.25..46.26 rows=1 width=8)",
            "  ->  Hash Join  (cost=23.75..45.62 rows=250 width=0)",
            "        Hash Cond: (d1.b = d2.b)",
            "        ->  Seq Scan on d1  (cost=0.00..17.50 rows=500 width=8)",
            "              Filter: (a = 1)",
            "        ->  Hash  (cost=17.50..17.50 rows=500 width=8)",
            "              ->  Seq Scan on d2  (cost=0.00..17.50 rows=500 width=8)",
            "                    Filter: (a = 1)",
        ],
    ),
    "a class constant join sorts on its class's select list member": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select k.b, e.b from e join k on e.a = k.a and e.b = k.b where e.a "
        "= 3 order by e.b",
        [
            "Sort  (cost=25.81..25.82 rows=1 width=6)",
            "  Sort Key: k.b",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "        Join Filter: (e.b = k.b)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a class constant join's redundant sort keys are dropped": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select e.b, k.b from e join k on e.a = k.a and e.b = k.b where e.a "
        "= 3 order by e.b, e.a, k.b",
        [
            "Sort  (cost=25.81..25.82 rows=1 width=10)",
            "  Sort Key: e.b",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=10)",
            "        Join Filter: (e.b = k.b)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a class constant merge join gives the order by": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select e5.c from e5 join k5 on e5.a = k5.a and e5.c = k5.c where "
        "e5.a = 3 order by k5.c desc",
        [
            "Merge Join  (cost=37.33..37.59 rows=14 width=8)",
            "  Merge Cond: (e5.c = k5.c)",
            "  ->  Sort  (cost=18.67..18.69 rows=10 width=8)",
            "        Sort Key: e5.c DESC",
            "        ->  Seq Scan on e5  (cost=0.00..18.50 rows=10 width=8)",
            "              Filter: (a = 3)",
            "  ->  Sort  (cost=18.67..18.69 rows=10 width=8)",
            "        Sort Key: k5.c DESC",
            "        ->  Seq Scan on k5  (cost=0.00..18.50 rows=10 width=8)",
            "              Filter: (a = 3)",
        ],
    ),
    "a class constant merge join wins under a small limit": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select e5.c from e5 join k5 on e5.b = k5.b and e5.c = k5.c where "
        "e5.b = 'v3' order by e5.c limit 3",
        [
            "Limit  (cost=43.64..43.69 rows=3 width=4)",
            "  ->  Merge Join  (cost=43.64..65.58 rows=1429 width=4)",
            "        Merge Cond: (e5.c = k5.c)",
            "        ->  Sort  (cost=21.82..22.07 rows=100 width=7)",
            "              Sort Key: e5.c",
            "              ->  Seq Scan on e5  (cost=0.00..18.50 rows=100 width=7)",
            "                    Filter: (b = 'v3'::text)",
            "        ->  Sort  (cost=21.82..22.07 rows=100 width=7)",
            "              Sort Key: k5.c",
            "              ->  Seq Scan on k5  (cost=0.00..18.50 rows=100 width=7)",
            "                    Filter: (b = 'v3'::text)",
        ],
    ),
    "a class constant hash join is sorted under a limit": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain select d1.b from d1 join d2 on d1.a = d2.a and d1.b = d2.b where "
        "d1.a = 1 order by d1.b limit 5",
        [
            "Limit  (cost=49.78..49.79 rows=5 width=4)",
            "  ->  Sort  (cost=49.78..50.40 rows=250 width=4)",
            "        Sort Key: d1.b",
            "        ->  Hash Join  (cost=23.75..45.62 rows=250 width=4)",
            "              Hash Cond: (d1.b = d2.b)",
            "              ->  Seq Scan on d1  (cost=0.00..17.50 rows=500 width=8)",
            "                    Filter: (a = 1)",
            "              ->  Hash  (cost=17.50..17.50 rows=500 width=8)",
            "                    ->  Seq Scan on d2  (cost=0.00..17.50 rows=500 width=8)",
            "                          Filter: (a = 1)",
        ],
    ),
    "verbose of a class constant join's join filter": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain verbose select e.b, k.b from e join k on e.a = k.a and e.b = k.b where e.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "  Output: e.b, k.b",
            "  Inner Unique: true",
            "  Join Filter: (e.b = k.b)",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=1 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a = 3)",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.29 rows=1 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = 3)",
        ],
    ),
    "verbose of a class constant hash join": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain verbose select d1.b from d1 join d2 on d1.a = d2.a and d1.b = d2.b where d1.a = 1",
        [
            "Hash Join  (cost=23.75..45.62 rows=250 width=4)",
            "  Output: d1.b",
            "  Hash Cond: (d1.b = d2.b)",
            "  ->  Seq Scan on public.d1  (cost=0.00..17.50 rows=500 width=8)",
            "        Output: d1.a, d1.b",
            "        Filter: (d1.a = 1)",
            "  ->  Hash  (cost=17.50..17.50 rows=500 width=8)",
            "        Output: d2.a, d2.b",
            "        ->  Seq Scan on public.d2  (cost=0.00..17.50 rows=500 width=8)",
            "              Output: d2.a, d2.b",
            "              Filter: (d2.a = 1)",
        ],
    ),
    "verbose of a class constant merge join": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain verbose select e5.c from e5 join k5 on e5.a = k5.a and e5.c = k5.c "
        "where e5.a = 3 order by k5.c",
        [
            "Merge Join  (cost=37.33..37.59 rows=14 width=8)",
            "  Output: e5.c, k5.c",
            "  Merge Cond: (e5.c = k5.c)",
            "  ->  Sort  (cost=18.67..18.69 rows=10 width=8)",
            "        Output: e5.c, e5.a",
            "        Sort Key: e5.c",
            "        ->  Seq Scan on public.e5  (cost=0.00..18.50 rows=10 width=8)",
            "              Output: e5.c, e5.a",
            "              Filter: (e5.a = 3)",
            "  ->  Sort  (cost=18.67..18.69 rows=10 width=8)",
            "        Output: k5.c, k5.a",
            "        Sort Key: k5.c",
            "        ->  Seq Scan on public.k5  (cost=0.00..18.50 rows=10 width=8)",
            "              Output: k5.c, k5.a",
            "              Filter: (k5.a = 3)",
        ],
    ),
    "analyze of a class constant hash join": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain (analyze, costs off, timing off, summary off) select d1.b from d1 "
        "join d2 on d1.a = d2.a and d1.b = d2.b where d1.a = 1",
        [
            "Hash Join (actual rows=500 loops=1)",
            "  Hash Cond: (d1.b = d2.b)",
            "  ->  Seq Scan on d1 (actual rows=500 loops=1)",
            "        Filter: (a = 1)",
            "        Rows Removed by Filter: 500",
            "  ->  Hash (actual rows=500 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 28kB",
            "        ->  Seq Scan on d2 (actual rows=500 loops=1)",
            "              Filter: (a = 1)",
            "              Rows Removed by Filter: 500",
        ],
    ),
    "analyze of a class constant merge join": (
        "RP-1320:fixed",
        _CLASS_JOINS,
        "explain (analyze, costs off, timing off, summary off) select e5.c from e5 "
        "join k5 on e5.a = k5.a and e5.c = k5.c where e5.a = 3 order by k5.c",
        [
            "Merge Join (actual rows=16 loops=1)",
            "  Merge Cond: (e5.c = k5.c)",
            "  ->  Sort (actual rows=10 loops=1)",
            "        Sort Key: e5.c",
            "        Sort Method: quicksort  Memory: 25kB",
            "        ->  Seq Scan on e5 (actual rows=10 loops=1)",
            "              Filter: (a = 3)",
            "              Rows Removed by Filter: 990",
            "  ->  Sort (actual rows=16 loops=1)",
            "        Sort Key: k5.c",
            "        Sort Method: quicksort  Memory: 25kB",
            "        ->  Seq Scan on k5 (actual rows=10 loops=1)",
            "              Filter: (a = 3)",
            "              Rows Removed by Filter: 990",
        ],
    ),
    "a class constant join's filter keeps its order with the right side outer": (
        "RP-1673",
        _CLASS_JOINS,
        "explain select e5.c from e5 join e on e.a = e5.a and e.b = e5.b where e.a = 3",
        [
            "Nested Loop  (cost=0.00..36.12 rows=1 width=4)",
            "  Join Filter: (e5.b = e.b)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on e5  (cost=0.00..18.50 rows=10 width=11)",
            "        Filter: (a = 3)",
        ],
    ),
    "a join on two keys scans both beside a where": (
        "RP-1674",
        _CLASS_JOINS,
        "explain select e5.c from e join e5 on e.a = e5.a and e.b = e5.b where e.a = 3",
        [
            "Nested Loop  (cost=0.00..36.12 rows=1 width=4)",
            "  Join Filter: (e.b = e5.b)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on e5  (cost=0.00..18.50 rows=10 width=11)",
            "        Filter: (a = 3)",
        ],
    ),
    "a class constant hash join under a small limit": (
        "RP-1320",
        _CLASS_JOINS,
        "explain select d1.b from d1 join d2 on d1.a = d2.a and d1.b = d2.b where d1.a = 1 limit 5",
        [
            "Limit  (cost=23.75..24.19 rows=5 width=4)",
            "  ->  Hash Join  (cost=23.75..45.62 rows=250 width=4)",
            "        Hash Cond: (d1.b = d2.b)",
            "        ->  Seq Scan on d1  (cost=0.00..17.50 rows=500 width=8)",
            "              Filter: (a = 1)",
            "        ->  Hash  (cost=17.50..17.50 rows=500 width=8)",
            "              ->  Seq Scan on d2  (cost=0.00..17.50 rows=500 width=8)",
            "                    Filter: (a = 1)",
        ],
    ),
    "a class constant nested loop under a small limit": (
        "RP-1320",
        _CLASS_JOINS,
        "explain select d1.b from d1 join d2 on d1.a = d2.a where d1.a = 1 limit 5",
        [
            "Limit  (cost=0.00..0.06 rows=5 width=4)",
            "  ->  Nested Loop  (cost=0.00..3161.25 rows=250000 width=4)",
            "        ->  Seq Scan on d1  (cost=0.00..17.50 rows=500 width=8)",
            "              Filter: (a = 1)",
            "        ->  Materialize  (cost=0.00..20.00 rows=500 width=4)",
            "              ->  Seq Scan on d2  (cost=0.00..17.50 rows=500 width=4)",
            "                    Filter: (a = 1)",
        ],
    ),
    "a class constant join merges through an index on its further key": (
        "RP-1320",
        _CLASS_JOINS + _CLASS_INDEXED,
        "explain select pk.c from pk join e5 on pk.a = e5.a and pk.b = e5.c where pk.a = 3",
        [
            "Merge Join  (cost=18.95..26.17 rows=10 width=4)",
            "  Merge Cond: (pk.b = e5.c)",
            "  ->  Index Scan using pk_pkey on pk  (cost=0.29..101.03 rows=100 width=12)",
            "        Index Cond: (a = 3)",
            "  ->  Sort  (cost=18.67..18.69 rows=10 width=8)",
            "        Sort Key: e5.c",
            "        ->  Seq Scan on e5  (cost=0.00..18.50 rows=10 width=8)",
            "              Filter: (a = 3)",
        ],
    ),
    "a class constant join hashes beside an index on its further key": (
        "RP-1320",
        _CLASS_JOINS,
        "explain select e.b, k.b from e join k on e.a = k.a and e.b = k.b where e.b = 'v3'",
        [
            "Hash Join  (cost=18.75..36.51 rows=10 width=6)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = 'v3'::text)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    "a class constant join whose equalities share a member": (
        "RP-1320",
        _CLASS_JOINS,
        "explain (costs off) select e5.c from e5 join k5 on e5.a = k5.a and e5.c = "
        "k5.c and e5.c = k5.a where e5.a = 3",
        [
            "Nested Loop",
            "  ->  Seq Scan on e5",
            "        Filter: ((c = 3) AND (a = 3))",
            "  ->  Seq Scan on k5",
            "        Filter: ((c = 3) AND (a = 3))",
        ],
    ),
    "a class constant join beside a third table": (
        "RP-1320",
        _CLASS_JOINS,
        "explain (costs off) select e.b from e join k on e.a = k.a and e.b = k.b, "
        "d1 where e.a = 3 and d1.b = 5",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (e.b = k.b)",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Seq Scan on d1",
            "        Filter: (b = 5)",
        ],
    ),
    "analyze of an aggregate over a hash join": (
        "RP-1675",
        _CLASS_JOINS,
        "explain (analyze, costs off, timing off, summary off) select count(*) "
        "from d1 join d2 on d1.b = d2.b",
        [
            "Aggregate (actual rows=1 loops=1)",
            "  ->  Hash Join (actual rows=1000 loops=1)",
            "        Hash Cond: (d1.b = d2.b)",
            "        ->  Seq Scan on d1 (actual rows=1000 loops=1)",
            "        ->  Hash (actual rows=1000 loops=1)",
            "              Buckets: 1024  Batches: 1  Memory Usage: 44kB",
            "              ->  Seq Scan on d2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured likewise (fixed, RP-1138): the plain LIMIT, an OFFSET, a
    # LEFT join under a LIMIT, and the further equality written the other
    # way round or repeated, each the Nested Loop the class leaves.
    "a class constant join under a bare limit is a nested loop": (
        "RP-1138",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 limit 2",
        [
            "Limit  (cost=0.28..25.80 rows=1 width=6)",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a class constant join under a sorted limit and offset is priced": (
        "RP-1138",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 "
        "order by e.b limit 2 offset 1",
        [
            "Limit  (cost=25.82..25.82 rows=1 width=6)",
            "  ->  Sort  (cost=25.81..25.82 rows=1 width=6)",
            "        Sort Key: e.b",
            "        ->  Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "              ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "                    Filter: (a = 3)",
            "              ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "                    Index Cond: (a = 3)",
        ],
    ),
    "a class constant left join under a limit is a nested loop": (
        "RP-1138",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a = 3 limit 5",
        [
            "Limit  (cost=0.28..25.80 rows=1 width=6)",
            "  ->  Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=6)",
            "        Join Filter: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a class constant join's further equality is priced in its join filter": (
        "RP-1138",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and k.b = e.b "
        "and e.b = k.b where k.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "  Join Filter: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise (fixed): the scan is priced for the two quals it
    # prints. Its `<>` is lowered as an `$and` of its own, nested beside
    # the other qual, which the count of the quals already pushed to the
    # scan did not look into, so the `<>` was counted again.
    "a class constant scan beside another qual is priced for its two quals": (
        "RP-1139",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 and e.b <> 'x'",
        [
            "Nested Loop  (cost=0.28..28.30 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((b <> 'x'::text) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1139, fixed): the
    # same with no class constant, a range beside the `<>`.
    "a scan's `<>` beside a range is priced for its two quals": (
        "RP-1139",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a < 3 and e.b <> 'x'",
        [
            "Nested Loop  (cost=0.28..36.60 rows=2 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=2 width=7)",
            "        Filter: ((a < 3) AND (b <> 'x'::text))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1065, fixed): the class's equality keeps the place of the class's
    # first source clause among the scan's quals, the classes in the order
    # `deconstruct_jointree` makes them -- a JOIN's ON before the WHERE --
    # after the scan's other quals.
    "a class constant's equality keeps its class's place among the quals": (
        "RP-1101",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e, k where e.a = k.a and e.a = 3 and e.b = 'v3'",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (b = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class made after another keeps its place after it": (
        "RP-1101",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e, k where e.b = 'v3' and e.a = k.a and e.a = 3",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((b = 'v3'::text) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class made by the join clause goes ahead of the where's": (
        "RP-1101",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e, k where e.a = k.a and e.b = 'v3' and e.a = 3",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (b = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "an on's one-table equality makes its class first": (
        "RP-1101",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.b = 'v3' and e.a = k.a"
        " where e.a = 3",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((b = 'v3'::text) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "the generated side's class equality keeps its class's place": (
        "RP-1101",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e, k"
        " where e.a = k.a and k.a = 3 and e.b > 'a' and e.b = 'v3'",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((b > 'a'::text) AND (a = 3) AND (b = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Found while working RP-1101, on the same cluster (fixed, RP-1147):
    # an expression conjunct on the fixed side left the class-constant
    # join a Hash Join. The side is its sequential scan running the
    # expression per row, and `order_qual_clauses` puts the class's
    # one-operator equality before the two-operator expression.
    "a class constant join beside an expression qual is a nested loop": (
        "RP-1147",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a"
        " where e.a = 3 and length(e.b) > 1",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (length(b) > 1))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class constant join beside an expression qual is priced": (
        "RP-1147",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 and lower(e.b) = 'v3'",
        [
            "Nested Loop  (cost=0.28..30.80 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "        Filter: ((a = 3) AND (lower(b) = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # The constant on the other side: the class's equality generated on
    # `e` goes before its costlier expression, not after it.
    "a class constant from the other side beside an expression qual": (
        "RP-1147",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where k.a = 3 and length(e.b) > 1",
        [
            "Nested Loop  (cost=0.28..30.80 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "        Filter: ((a = 3) AND (length(b) > 1))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a comma join's class constant beside an expression qual": (
        "RP-1147",
        _ANALYSED,
        "explain select e.b, k.b from e, k where e.a = k.a and k.a = 3"
        " and e.b = 'v3' and length(e.b) > 1",
        [
            "Nested Loop  (cost=0.28..33.30 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..25.00 rows=1 width=7)",
            "        Filter: ((a = 3) AND (b = 'v3'::text) AND (length(b) > 1))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Found while working RP-1147, on a private PostgreSQL 15.20 cluster:
    # an IN list of three costs one and a half operators
    # (`cost_qual_eval`'s ScalarArrayOpExpr), more than the class's
    # equality, which `order_qual_clauses` puts first. It went last.
    "a class equality goes before a costlier IN list": (
        "RP-1300",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a"
        " where k.a = 3 and e.b in ('v1', 'v3', 'v5')",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (b = ANY ('{v1,v3,v5}'::text[])))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    # The rest measured likewise while working RP-1300. Two elements cost
    # the equality's one operator, and the sort is stable: it stays last.
    "a class equality stays after an IN list of two": (
        "RP-1300",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where k.a = 3"
        " and e.b in ('v1', 'v3')",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((b = ANY ('{v1,v3}'::text[])) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class equality goes before an OR": (
        "RP-1300",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where k.a = 3"
        " and (e.b = 'v3' or e.b > 'v5')",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND ((b = 'v3'::text) OR (b > 'v5'::text)))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class equality goes between a cheap qual and a costlier one": (
        "RP-1300",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where k.a = 3"
        " and e.b in ('v1', 'v3', 'v5') and e.b <> 'v9'",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((b <> 'v9'::text) AND (a = 3) AND (b = ANY ('{v1,v3,v5}'::text[])))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's class equality goes before a costlier IN list": (
        "RP-1300",
        _UNINDEXED_PAIR,
        "explain (costs off) select e2.b, e.b from e2 left join e on e.a = e2.a"
        " and e.b in ('v1', 'v3', 'v5') where e2.a = 3",
        [
            "Nested Loop Left Join",
            "  Join Filter: (e.a = e2.a)",
            "  ->  Seq Scan on e2",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (b = ANY ('{v1,v3,v5}'::text[])))",
        ],
    ),
    # A conjunct was split at any AND, so the equality printed inside the
    # OR; beside a literal holding one, or a bare boolean, it was lost.
    "a class equality beside an AND inside an OR": (
        "RP-1547",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where k.a = 3"
        " and (e.b = 'v3' or (e.b > 'v5' and e.b < 'v8'))",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND ((b = 'v3'::text) OR ((b > 'v5'::text)"
            " AND (b < 'v8'::text))))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class equality beside an AND inside a literal": (
        "RP-1547",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where k.a = 3"
        " and e.b <> 'x) AND (y'",
        [
            "Nested Loop",
            "  ->  Seq Scan on e",
            "        Filter: ((b <> 'x) AND (y'::text) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class equality beside a boolean column": (
        "RP-1547",
        _BOOLEAN,
        "explain (costs off) select d.b, k.b from d join k on d.a = k.a where k.a = 3 and d.t",
        [
            "Nested Loop",
            "  ->  Seq Scan on d",
            "        Filter: (t AND (a = 3))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's class equality goes before its ON's constant": (
        "RP-1548",
        _UNINDEXED_PAIR,
        "explain (costs off) select e2.b, e.b from e2 left join e on e.a = e2.a"
        " and e.b = 'v3' where e2.a = 3",
        [
            "Nested Loop Left Join",
            "  Join Filter: (e.a = e2.a)",
            "  ->  Seq Scan on e2",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (b = 'v3'::text))",
        ],
    ),
    "a left join's fixed outer key beside an expression on its nullable side": (
        "RP-1549",
        _UNINDEXED_PAIR,
        "explain (costs off) select e2.b, e.b from e2 left join e on e.a = e2.a"
        " and length(e.b) > 1 where e2.a = 3",
        [
            "Nested Loop Left Join",
            "  Join Filter: (e.a = e2.a)",
            "  ->  Seq Scan on e2",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on e",
            "        Filter: ((a = 3) AND (length(b) > 1))",
        ],
    ),
    "a class constant join beside a NOT of a boolean column": (
        "RP-1550",
        _BOOLEAN,
        "explain (costs off) select d.b, k.b from d join k on d.a = k.a where k.a = 3 and not d.t",
        [
            "Nested Loop",
            "  ->  Seq Scan on d",
            "        Filter: ((NOT t) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Found likewise: the expression on the indexed side is its Index
    # Scan's Filter beside the class's Index Cond.
    "a class constant join beside an expression qual on the indexed side": (
        "RP-1301",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 and length(k.b) > 1",
        [
            "Nested Loop  (cost=0.28..25.81 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "        Filter: (length(b) > 1)",
        ],
    ),
    # Measured likewise (RP-1301): each path a side's quals reach filters the
    # rows it fetches by the expression, whichever one wins.
    "a class constant join beside an expression qual on both sides": (
        "RP-1301",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a"
        " where e.a = 3 and length(k.b) > 1 and length(e.b) > 1",
        [
            "Nested Loop  (cost=0.28..30.81 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "        Filter: ((a = 3) AND (length(b) > 1))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "        Filter: (length(b) > 1)",
        ],
    ),
    "a class constant join beside an expression qual an index holds": (
        "RP-1301",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a where e.a = 3 and k.a % 2 = 1",
        [
            "Nested Loop  (cost=0.28..25.81 rows=1 width=3)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=4)",
            "        Index Cond: (a = 3)",
            "        Filter: ((a % 2) = 1)",
        ],
    ),
    "a class constant join beside an expression qual on a bitmap scan": (
        "RP-1301",
        _EXPR_INDEXED,
        "explain select e.b, x.b from e join x on e.a = x.a where e.a = 3 and length(x.b) > 1",
        [
            "Nested Loop  (cost=5.04..52.62 rows=33 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Bitmap Heap Scan on x  (cost=5.04..34.79 rows=33 width=7)",
            "        Recheck Cond: (a = 3)",
            "        Filter: (length(b) > 1)",
            "        ->  Bitmap Index Scan on x_a  (cost=0.00..5.03 rows=100 width=0)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed key beside an expression qual on the indexed side": (
        "RP-1301",
        _ANALYSED,
        "explain select e.b, k.b from k left join e on e.a = k.a where k.a = 3 and length(k.b) > 1",
        [
            "Nested Loop Left Join  (cost=0.28..25.81 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "        Filter: (length(b) > 1)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
        ],
    ),
    # Alone in the FROM (RP-1545): a sequential scan where that is cheaper,
    # an index-only scan, and a BitmapOr.
    "a wide range beside an expression filter is a sequential scan": (
        "RP-1545",
        _ANALYSED_CHAIN,
        "explain select a from k1000 where a < 900 and length(c) > 1",
        [
            "Seq Scan on k1000  (cost=0.00..23.50 rows=300 width=4)",
            "  Filter: ((a < 900) AND (length(c) > 1))",
        ],
    ),
    "a range beside an expression filter the index holds is index only": (
        "RP-1545",
        _ANALYSED_CHAIN,
        "explain select a from k1000 where a < 20 and a % 2 = 1",
        [
            "Index Only Scan using k1000_pkey on k1000  (cost=0.28..8.70 rows=1 width=4)",
            "  Index Cond: (a < 20)",
            "  Filter: ((a % 2) = 1)",
        ],
    ),
    "an OR beside an expression filter is a BitmapOr": (
        "RP-1545",
        _ANALYSED_CHAIN,
        "explain select * from i3000 where (a = 7 or b = 9) and length(c) > 1",
        [
            "Bitmap Heap Scan on i3000  (cost=9.03..27.25 rows=20 width=11)",
            "  Recheck Cond: ((a = 7) OR (b = 9))",
            "  Filter: (length(c) > 1)",
            "  ->  BitmapOr  (cost=9.03..9.03 rows=61 width=0)",
            "        ->  Bitmap Index Scan on i3000_pkey  (cost=0.00..4.29 rows=1 width=0)",
            "              Index Cond: (a = 7)",
            "        ->  Bitmap Index Scan on i3000_b  (cost=0.00..4.73 rows=60 width=0)",
            "              Index Cond: (b = 9)",
        ],
    ),
    # Found while working RP-1301, on the same cluster (fixed): the scan an
    # equality on the key reads printed zeros, and a total of 16.005
    # printed as 16.00, its startup added before its run cost was summed.
    "an equality beside an expression filter is priced": (
        "RP-1554",
        _ANALYSED_CHAIN,
        "explain select a from k1000 where a = 5 and length(c) > 1",
        [
            "Index Scan using k1000_pkey on k1000  (cost=0.28..8.30 rows=1 width=4)",
            "  Index Cond: (a = 5)",
            "  Filter: (length(c) > 1)",
        ],
    ),
    "a bitmap scan beside an expression filter rounds its total": (
        "RP-1555",
        _EXPR_INDEXED,
        "explain select a from ac where a < 30 and length(b) > 1",
        [
            "Bitmap Heap Scan on ac  (cost=4.50..16.01 rows=10 width=4)",
            "  Recheck Cond: (a < 30)",
            "  Filter: (length(b) > 1)",
            "  ->  Bitmap Index Scan on ac_ac  (cost=0.00..4.50 rows=29 width=0)",
            "        Index Cond: (a < 30)",
        ],
    ),
    # Found likewise, open.
    "an expression filter beside an index range under a limit": (
        "RP-1551",
        _ANALYSED_CHAIN,
        "explain select a from k1000 where a < 20 and length(c) > 1 limit 2",
        [
            "Limit  (cost=0.28..3.08 rows=2 width=4)",
            "  ->  Index Scan using k1000_pkey on k1000  (cost=0.28..8.70 rows=6 width=4)",
            "        Index Cond: (a < 20)",
            "        Filter: (length(c) > 1)",
        ],
    ),
    "an expression filter beside an index range under a sort": (
        "RP-1551",
        _ANALYSED_CHAIN,
        "explain select a from k1000 where a < 20 and length(c) > 1 order by b",
        [
            "Sort  (cost=8.78..8.80 rows=6 width=8)",
            "  Sort Key: b",
            "  ->  Index Scan using k1000_pkey on k1000  (cost=0.28..8.70 rows=6 width=8)",
            "        Index Cond: (a < 20)",
            "        Filter: (length(c) > 1)",
        ],
    ),
    "an expression filter beside an index range under an aggregate": (
        "RP-1551",
        _ANALYSED_CHAIN,
        "explain select count(*) from k1000 where a < 20 and length(c) > 1",
        [
            "Aggregate  (cost=8.72..8.73 rows=1 width=8)",
            "  ->  Index Scan using k1000_pkey on k1000  (cost=0.28..8.70 rows=6 width=0)",
            "        Index Cond: (a < 20)",
            "        Filter: (length(c) > 1)",
        ],
    ),
    "a class constant join with a further equality beside an expression qual": (
        "RP-1552",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and e.b = k.b"
        " where e.a = 3 and length(k.b) > 1",
        [
            "Nested Loop  (cost=0.28..25.81 rows=1 width=6)",
            "  Join Filter: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "        Filter: (length(b) > 1)",
        ],
    ),
    "a range over a never analysed table is a bitmap scan": (
        "RP-1553",
        _NEVER_KEYED,
        "explain select b from u where a < 20",
        [
            "Bitmap Heap Scan on u  (cost=7.43..22.72 rows=423 width=32)",
            "  Recheck Cond: (a < 20)",
            "  ->  Bitmap Index Scan on u_pkey  (cost=0.00..7.33 rows=423 width=0)",
            "        Index Cond: (a < 20)",
        ],
    ),
    "a class constant join over never analysed tables": (
        "RP-1553",
        _NEVER_KEYED,
        "explain select w.b, u.b from w join u on w.a = u.a where w.a = 3",
        [
            "Nested Loop  (cost=0.15..34.11 rows=6 width=64)",
            "  ->  Index Scan using u_pkey on u  (cost=0.15..8.17 rows=1 width=36)",
            "        Index Cond: (a = 3)",
            "  ->  Seq Scan on w  (cost=0.00..25.88 rows=6 width=36)",
            "        Filter: (a = 3)",
        ],
    ),
    # Found likewise: under a plain Aggregate the join beside an
    # expression qual was drawn under a Subquery Scan with no name
    # (RP-1302, fixed).
    "a plain aggregate over a class constant join beside an expression qual": (
        "RP-1302",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a where e.a = 3 and length(e.b) > 1",
        [
            "Aggregate  (cost=30.80..30.82 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.28..30.80 rows=1 width=0)",
            "        ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=4)",
            "              Filter: ((a = 3) AND (length(b) > 1))",
            "        ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "              Index Cond: (a = 3)",
        ],
    ),
    # The same wrapper over other joins: the select the planner filters a
    # join's rows in is no node of the plan (measured on a private
    # PostgreSQL 15.20 cluster).
    "a plain aggregate over a hash join beside an expression qual": (
        "RP-1302",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a where length(e.b) > 1",
        [
            "Aggregate  (cost=47.08..47.09 rows=1 width=8)",
            "  ->  Hash Join  (cost=24.16..46.24 rows=333 width=0)",
            "        Hash Cond: (k.a = e.a)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Hash  (cost=20.00..20.00 rows=333 width=4)",
            "              ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=4)",
            "                    Filter: (length(b) > 1)",
        ],
    ),
    "a plain aggregate of both sides beside an expression qual": (
        "RP-1302",
        _ANALYSED,
        "explain select count(k.b), max(e.b) from e join k on e.a = k.a"
        " where e.a = 3 and length(e.b) > 1",
        [
            "Aggregate  (cost=30.81..30.82 rows=1 width=40)",
            "  ->  Nested Loop  (cost=0.28..30.80 rows=1 width=6)",
            "        ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "              Filter: ((a = 3) AND (length(b) > 1))",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a plain aggregate beside an expression qual on the indexed side": (
        "RP-1302",
        _ANALYSED,
        "explain select sum(k.a) from e join k on e.a = k.a where e.a = 3 and length(k.b) > 1",
        [
            "Aggregate  (cost=25.81..25.82 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.28..25.81 rows=1 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=4)",
            "              Index Cond: (a = 3)",
            "              Filter: (length(b) > 1)",
        ],
    ),
    "a plain aggregate over a comma join beside an expression qual": (
        "RP-1302",
        _ANALYSED,
        "explain select count(*) from e, k where e.a = k.a and e.a = 3 and length(e.b) > 1",
        [
            "Aggregate  (cost=30.80..30.82 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.28..30.80 rows=1 width=0)",
            "        ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=4)",
            "              Filter: ((a = 3) AND (length(b) > 1))",
            "        ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a plain aggregate over a join filter of two expressions": (
        "RP-1302",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a where length(e.b) > length(k.b)",
        [
            "Aggregate  (cost=45.96..45.97 rows=1 width=8)",
            "  ->  Hash Join  (cost=27.50..45.12 rows=333 width=0)",
            "        Hash Cond: (e.a = k.a)",
            "        Join Filter: (length(e.b) > length(k.b))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a plain aggregate over a dummy join beside an expression qual": (
        "RP-1302",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a"
        " where e.a = 3 and k.a = 4 and length(e.b) > 1",
        [
            "Aggregate  (cost=0.00..0.01 rows=1 width=8)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=0)",
            "        One-Time Filter: false",
        ],
    ),
    # Found while working RP-1302, each measured likewise.
    "a cross join beside an expression qual is priced": (
        "RP-1565",
        _ANALYSED,
        "explain select e.b from e cross join k where length(e.b) > 1",
        [
            "Nested Loop  (cost=0.00..4198.33 rows=333000 width=3)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=0)",
            "  ->  Materialize  (cost=0.00..21.66 rows=333 width=3)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=3)",
            "              Filter: (length(b) > 1)",
        ],
    ),
    "a not-equal join beside an expression qual is priced": (
        "RP-1565",
        _ANALYSED,
        "explain select e.b from e join k on e.a <> k.a where length(e.b) > 1",
        [
            "Nested Loop  (cost=0.00..5030.83 rows=332667 width=3)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Materialize  (cost=0.00..21.66 rows=333 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "              Filter: (length(b) > 1)",
        ],
    ),
    "an inequality join beside an expression qual reads the index": (
        "RP-1565",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a where length(e.b) > 1",
        [
            "Nested Loop  (cost=0.28..3201.02 rows=111000 width=3)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "        Filter: (length(b) > 1)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..6.22 rows=333 width=4)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    "a join of an index range beside an expression qual is priced": (
        "RP-1565",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a where e.b || 'x' = 'v1x' and k.a < 50",
        [
            "Merge Join  (cost=20.33..29.35 rows=1 width=3)",
            "  Merge Cond: (e.a = k.a)",
            "  ->  Sort  (cost=20.06..20.07 rows=5 width=7)",
            "        Sort Key: e.a",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=5 width=7)",
            "              Filter: ((b || 'x'::text) = 'v1x'::text)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..9.13 rows=49 width=4)",
            "        Index Cond: (a < 50)",
        ],
    ),
    "a left join's is null filter beside an expression qual is priced": (
        "RP-1565",
        _ANALYSED,
        "explain select e.b from e left join k on e.a = k.a where length(e.b) > 1 and k.b is null",
        [
            "Hash Right Join  (cost=24.16..46.24 rows=1 width=3)",
            "  Hash Cond: (k.a = e.a)",
            "  Filter: (k.b IS NULL)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "              Filter: (length(b) > 1)",
        ],
    ),
    "a having prints its filter": (
        "RP-1566",
        _ANALYSED,
        "explain (costs off) select count(*) from e having count(*) > 0",
        [
            "Aggregate",
            "  Filter: (count(*) > 0)",
            "  ->  Seq Scan on e",
        ],
    ),
    "a grouped having prints its filter": (
        "RP-1566",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e group by e.b having count(*) > 0",
        [
            "HashAggregate",
            "  Group Key: b",
            "  Filter: (count(*) > 0)",
            "  ->  Seq Scan on e",
        ],
    ),
    "an aggregate over a joined subquery prints the join": (
        "RP-1567",
        _ANALYSED,
        "explain (costs off) select count(*) from (select e.b from e join k on e.a = k.a) s",
        [
            "Aggregate",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    "an aggregate over a three-table chain is searched": (
        "RP-1568",
        _EXPR_INDEXED,
        "explain (costs off) select count(*) from e join k on e.a = k.a join x on x.a = k.a",
        [
            "Aggregate",
            "  ->  Hash Join",
            "        Hash Cond: (x.a = e.a)",
            "        ->  Seq Scan on x",
            "        ->  Hash",
            "              ->  Hash Join",
            "                    Hash Cond: (e.a = k.a)",
            "                    ->  Seq Scan on e",
            "                    ->  Hash",
            "                          ->  Seq Scan on k",
        ],
    ),
    "an aggregate of an expression over a join is priced": (
        "RP-1569",
        _ANALYSED,
        "explain select sum(e.a + k.a) from e join k on e.a = k.a",
        [
            "Aggregate  (cost=50.14..50.15 rows=1 width=8)",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=8)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "an aggregate over a join of an index range is priced": (
        "RP-1569",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a where e.b = 'v1' and k.a < 50",
        [
            "Aggregate  (cost=27.52..27.53 rows=1 width=8)",
            "  ->  Hash Join  (cost=9.75..27.51 rows=5 width=0)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "              Filter: (b = 'v1'::text)",
            "        ->  Hash  (cost=9.13..9.13 rows=49 width=4)",
            "              ->  Index Only Scan using k_pkey on k"
            "  (cost=0.28..9.13 rows=49 width=4)",
            "                    Index Cond: (a < 50)",
        ],
    ),
    "a lone expression filter under an aggregate": (
        "RP-1570",
        _ANALYSED,
        "explain select count(*) from e where length(b) > 1",
        [
            "Aggregate  (cost=20.83..20.84 rows=1 width=8)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=0)",
            "        Filter: (length(b) > 1)",
        ],
    ),
    # Found likewise: the Nested Loop a class's constant leaves counts its
    # scans under ANALYZE.
    "analyze of a class constant join": (
        "RP-1303",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select e.b, k.b from e join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop (actual rows=1 loops=1)",
            "  ->  Seq Scan on e (actual rows=1 loops=1)",
            "        Filter: (a = 3)",
            "        Rows Removed by Filter: 999",
            "  ->  Index Scan using k_pkey on k (actual rows=1 loops=1)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Likewise (RP-1303): its scans counted over joined rows, rescanned,
    # never run, through a bitmap or an index alone, and under an Aggregate.
    "analyze of a class constant join over joined rows": (
        "RP-1303",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select e.b as x, k.b as y"
        " from e join k on e.a = k.a where e.a = 3 and k.b = 'zz'",
        [
            "Nested Loop (actual rows=0 loops=1)",
            "  ->  Seq Scan on e (actual rows=1 loops=1)",
            "        Filter: (a = 3)",
            "        Rows Removed by Filter: 999",
            "  ->  Index Scan using k_pkey on k (actual rows=0 loops=1)",
            "        Index Cond: (a = 3)",
            "        Filter: (b = 'zz'::text)",
            "        Rows Removed by Filter: 1",
        ],
    ),
    "analyze of a class constant join never runs its inner side": (
        "RP-1303",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select e.b, k.b from e"
        " join k on e.a = k.a where e.a = 5000",
        [
            "Nested Loop (actual rows=0 loops=1)",
            "  ->  Seq Scan on e (actual rows=0 loops=1)",
            "        Filter: (a = 5000)",
            "        Rows Removed by Filter: 1000",
            "  ->  Index Scan using k_pkey on k (never executed)",
            "        Index Cond: (a = 5000)",
        ],
    ),
    "analyze of a class constant join never runs its inner side, json": (
        "RP-1303",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off, format json) select e.b"
        " from e join k on e.a = k.a where e.a = 5000",
        [
            "[\n"
            "  {\n"
            '    "Plan": {\n'
            '      "Node Type": "Nested Loop",\n'
            '      "Parallel Aware": false,\n'
            '      "Async Capable": false,\n'
            '      "Join Type": "Inner",\n'
            '      "Actual Rows": 0,\n'
            '      "Actual Loops": 1,\n'
            '      "Inner Unique": false,\n'
            '      "Plans": [\n'
            "        {\n"
            '          "Node Type": "Seq Scan",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Relation Name": "e",\n'
            '          "Alias": "e",\n'
            '          "Actual Rows": 0,\n'
            '          "Actual Loops": 1,\n'
            '          "Filter": "(a = 5000)",\n'
            '          "Rows Removed by Filter": 1000\n'
            "        },\n"
            "        {\n"
            '          "Node Type": "Index Only Scan",\n'
            '          "Parent Relationship": "Inner",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Scan Direction": "Forward",\n'
            '          "Index Name": "k_pkey",\n'
            '          "Relation Name": "k",\n'
            '          "Alias": "k",\n'
            '          "Actual Rows": 0,\n'
            '          "Actual Loops": 0,\n'
            '          "Index Cond": "(a = 5000)",\n'
            '          "Rows Removed by Index Recheck": 0,\n'
            '          "Heap Fetches": 0\n'
            "        }\n"
            "      ]\n"
            "    },\n"
            '    "Triggers": [\n'
            "    ]\n"
            "  }\n"
            "]",
        ],
    ),
    "analyze of a class constant join through a materialize": (
        "RP-1303",
        _CLASS_COUNTS,
        "explain (analyze, costs off, timing off, summary off) select m.b, w.b from m"
        " join w on m.a = w.a where m.a = 3",
        [
            "Nested Loop (actual rows=400 loops=1)",
            "  ->  Seq Scan on m (actual rows=100 loops=1)",
            "        Filter: (a = 3)",
            "        Rows Removed by Filter: 900",
            "  ->  Materialize (actual rows=4 loops=100)",
            "        ->  Seq Scan on w (actual rows=4 loops=1)",
            "              Filter: (a = 3)",
            "              Rows Removed by Filter: 16",
        ],
    ),
    "analyze of a class constant join never runs its inner seq scan": (
        "RP-1303",
        _CLASS_COUNTS,
        "explain (analyze, costs off, timing off, summary off) select m.b, w.b from m"
        " join w on m.a = w.a where m.a = 3 and m.b < 'a'",
        [
            "Nested Loop (actual rows=0 loops=1)",
            "  ->  Seq Scan on m (actual rows=0 loops=1)",
            "        Filter: ((b < 'a'::text) AND (a = 3))",
            "        Rows Removed by Filter: 1000",
            "  ->  Seq Scan on w (never executed)",
            "        Filter: (a = 3)",
        ],
    ),
    "analyze of a class constant join over a bitmap scan's filter": (
        "RP-1303",
        _CLASS_COUNTS,
        "explain (analyze, costs off, timing off, summary off) select ix.b, w.b from ix"
        " join w on ix.a = w.a where ix.a = 3 and ix.b = 'v3'",
        [
            "Nested Loop (actual rows=4 loops=1)",
            "  ->  Bitmap Heap Scan on ix (actual rows=1 loops=1)",
            "        Recheck Cond: (a = 3)",
            "        Filter: (b = 'v3'::text)",
            "        Rows Removed by Filter: 9",
            "        Heap Blocks: exact=5",
            "        ->  Bitmap Index Scan on ix_a (actual rows=10 loops=1)",
            "              Index Cond: (a = 3)",
            "  ->  Seq Scan on w (actual rows=4 loops=1)",
            "        Filter: (a = 3)",
            "        Rows Removed by Filter: 16",
        ],
    ),
    "analyze of a class constant join beside an expression filter": (
        "RP-1303",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select e.b, k.b from e"
        " join k on e.a = k.a where e.a = 3 and length(k.b) > 5",
        [
            "Nested Loop (actual rows=0 loops=1)",
            "  ->  Seq Scan on e (actual rows=1 loops=1)",
            "        Filter: (a = 3)",
            "        Rows Removed by Filter: 999",
            "  ->  Index Scan using k_pkey on k (actual rows=0 loops=1)",
            "        Index Cond: (a = 3)",
            "        Filter: (length(b) > 5)",
            "        Rows Removed by Filter: 1",
        ],
    ),
    "analyze of a class constant join under an aggregate": (
        "RP-1303",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select count(*) from e"
        " join k on e.a = k.a where e.a = 3",
        [
            "Aggregate (actual rows=1 loops=1)",
            "  ->  Nested Loop (actual rows=1 loops=1)",
            "        ->  Seq Scan on e (actual rows=1 loops=1)",
            "              Filter: (a = 3)",
            "              Rows Removed by Filter: 999",
            "        ->  Index Only Scan using k_pkey on k (actual rows=1 loops=1)",
            "              Index Cond: (a = 3)",
            "              Heap Fetches: 1",
        ],
    ),
    "analyze of a class constant join, verbose": (
        "RP-1303",
        _ANALYSED,
        "explain (analyze, verbose, costs off, timing off, summary off) select e.b, k.b"
        " from e join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop (actual rows=1 loops=1)",
            "  Output: e.b, k.b",
            "  ->  Seq Scan on public.e (actual rows=1 loops=1)",
            "        Output: e.a, e.b",
            "        Filter: (e.a = 3)",
            "        Rows Removed by Filter: 999",
            "  ->  Index Scan using k_pkey on public.k (actual rows=1 loops=1)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = 3)",
        ],
    ),
    # Found with it: a further equality on a side the class's constant
    # makes unique (`relation_has_unique_index_for` reads both).
    "a class constant join's further equality is inner unique, json": (
        "RP-1574",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off, format json) select e.b,"
        " k.b from e join k on e.a = k.a and e.b = k.b where e.a = 3",
        [
            "[\n"
            "  {\n"
            '    "Plan": {\n'
            '      "Node Type": "Nested Loop",\n'
            '      "Parallel Aware": false,\n'
            '      "Async Capable": false,\n'
            '      "Join Type": "Inner",\n'
            '      "Actual Rows": 1,\n'
            '      "Actual Loops": 1,\n'
            '      "Inner Unique": true,\n'
            '      "Join Filter": "(e.b = k.b)",\n'
            '      "Rows Removed by Join Filter": 0,\n'
            '      "Plans": [\n'
            "        {\n"
            '          "Node Type": "Seq Scan",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Relation Name": "e",\n'
            '          "Alias": "e",\n'
            '          "Actual Rows": 1,\n'
            '          "Actual Loops": 1,\n'
            '          "Filter": "(a = 3)",\n'
            '          "Rows Removed by Filter": 999\n'
            "        },\n"
            "        {\n"
            '          "Node Type": "Index Scan",\n'
            '          "Parent Relationship": "Inner",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Scan Direction": "Forward",\n'
            '          "Index Name": "k_pkey",\n'
            '          "Relation Name": "k",\n'
            '          "Alias": "k",\n'
            '          "Actual Rows": 1,\n'
            '          "Actual Loops": 1,\n'
            '          "Index Cond": "(a = 3)",\n'
            '          "Rows Removed by Index Recheck": 0\n'
            "        }\n"
            "      ]\n"
            "    },\n"
            '    "Triggers": [\n'
            "    ]\n"
            "  }\n"
            "]",
        ],
    ),
    # Found with it, still open.
    "analyze of a class constant join under a limit": (
        "RP-1571",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select e.b, k.b from e"
        " join k on e.a = k.a where e.a = 3 limit 1",
        [
            "Limit (actual rows=1 loops=1)",
            "  ->  Nested Loop (actual rows=1 loops=1)",
            "        ->  Seq Scan on e (actual rows=1 loops=1)",
            "              Filter: (a = 3)",
            "              Rows Removed by Filter: 2",
            "        ->  Index Scan using k_pkey on k (actual rows=1 loops=1)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "analyze of a three-table class constant chain": (
        "RP-1571",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select e.b, k.b, k2.b"
        " from e join k on e.a = k.a join k k2 on k2.a = k.a where e.a = 3",
        [
            "Nested Loop (actual rows=1 loops=1)",
            "  ->  Nested Loop (actual rows=1 loops=1)",
            "        ->  Seq Scan on e (actual rows=1 loops=1)",
            "              Filter: (a = 3)",
            "              Rows Removed by Filter: 999",
            "        ->  Index Scan using k_pkey on k (actual rows=1 loops=1)",
            "              Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k k2 (actual rows=1 loops=1)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "analyze of a class constant join over a dead version": (
        "RP-1572",
        _ANALYSED + ["update k set a = 2003 where a = 3", "insert into k values (3, 'x')"],
        "explain (analyze, costs off, timing off, summary off) select e.b from e join k"
        " on e.a = k.a where e.a = 3",
        [
            "Nested Loop (actual rows=1 loops=1)",
            "  ->  Seq Scan on e (actual rows=1 loops=1)",
            "        Filter: (a = 3)",
            "        Rows Removed by Filter: 999",
            "  ->  Index Only Scan using k_pkey on k (actual rows=1 loops=1)",
            "        Index Cond: (a = 3)",
            "        Heap Fetches: 2",
        ],
    ),
    "a class constant join beside an inequality": (
        "RP-1573",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where e.a = 3"
        " and e.b < k.b",
        [
            "Nested Loop",
            "  Join Filter: (e.b < k.b)",
            "  ->  Seq Scan on e",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class constant join beside an inequality in its on": (
        "RP-1573",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a and e.b < k.b"
        " where e.a = 3",
        [
            "Nested Loop",
            "  Join Filter: (e.b < k.b)",
            "  ->  Seq Scan on e",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Found likewise: a lone filtered Seq Scan under ANALYZE counts the
    # rows its Filter rejected (`nfiltered1`).
    "analyze of a lone filtered seq scan": (
        "RP-1304",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select e.b from e where e.a = 3",
        [
            "Seq Scan on e (actual rows=1 loops=1)",
            "  Filter: (a = 3)",
            "  Rows Removed by Filter: 999",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster and on 15.19 (found
    # while working RP-1065): the ON's
    # equality merges `e.a` and `k.a` into one class, the WHERE gives it two
    # constants, and `generate_base_implied_equalities_const` folds `4 = 3`
    # to a constant false join clause, which makes the join dummy (RP-1102,
    # fixed).
    "a class fixed to two constants is the empty result": (
        "RP-1102:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a where e.a = 3 and k.a = 4",
        [
            "Result",
            "  One-Time Filter: false",
        ],
    ),
    # Measured likewise (RP-1102, fixed): the class reaches a third relation
    # through a second ON.
    "a class fixed to two constants through a second join": (
        "RP-1102:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e join k on e.a = k.a "
        "join s on s.a = k.a where e.a = 3 and s.a = 4",
        [
            "Result",
            "  One-Time Filter: false",
        ],
    ),
    # Measured likewise: an int4 and an int8 column are one class, as
    # `integer_ops` holds both types' `=` (RP-1102, fixed).
    "a class of an int4 and an int8 column fixed to two constants": (
        "RP-1102:fixed",
        _REMOVABLE,
        "explain (costs off) select * from e join h on e.a = h.a where e.a = 3 and h.a = 4",
        [
            "Result",
            "  One-Time Filter: false",
        ],
    ),
    # Measured likewise: an inner ON's constant joins the class as the
    # WHERE's does (RP-1102, fixed).
    "a class fixed to two constants one of them in the on": (
        "RP-1102:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a and k.a = 4 where e.a = 3",
        [
            "Result",
            "  One-Time Filter: false",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-1102): the
    # WHERE's `k.a = 4` is strict on the nullable side, so
    # `reduce_outer_joins` makes the LEFT join inner before the classes are
    # built, and the class's two constants make it dummy (RP-1148, fixed).
    "a left join a strict where makes inner with its class fixed to two constants": (
        "RP-1148:fixed",
        _ANALYSED,
        "explain (costs off) select * from e left join k on e.a = k.a where e.a = 3 and k.a = 4",
        [
            "Result",
            "  One-Time Filter: false",
        ],
    ),
    "a left join's fixed outer key is the inner index's cond": (
        "RP-1103",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e left join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop Left Join",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1103): the same
    # LEFT join priced, the nullable side's constant its index's cond, the
    # ON the join filter; over 100 outer rows a Materialize of the one
    # inner row.
    "a priced left join's fixed outer key is the inner index's cond": (
        "RP-1103",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key over many outer rows materializes the inner": (
        "RP-1103",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select m.b, k.b from m left join k on m.a = k.a where m.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..28.29 rows=100 width=7)",
            "  Join Filter: (m.a = k.a)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Materialize  (cost=0.28..8.30 rows=1 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    # The outer key's class is created by the ON (`initialize_mergeclause_
    # eclasses`) before the WHERE's other class, so its constant comes first
    # whichever order the WHERE writes them (RP-1103).
    "a left join's fixed outer key leads the outer scan's filter": (
        "RP-1103",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.b = 'v3' and e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..28.30 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((a = 3) AND (b = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: the same Nested Loop
    # Left Join where the inner side is not unique, the select list is `*`,
    # the WHERE also tests the nullable side, or the inner side has no
    # index on its key (RP-1149).
    "a left join's fixed outer key over a non-unique inner index": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table n (a int, b text)",
            "create index n_a on n (a)",
            "insert into n select g, 'v' || g from generate_series(1, 1000) g",
            "analyze n",
        ],
        "explain select e.b, n.b from e left join n on e.a = n.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=7)",
            "  Join Filter: (e.a = n.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using n_a on n  (cost=0.28..8.29 rows=1 width=8)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key under select star": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=14)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a test of the nullable side": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a = 3 and k.b is null",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  Filter: (k.b IS NULL)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Found while working RP-1147: an expression qual on the preserved
    # side leaves it a Hash Left Join too.
    "a left join's fixed outer key beside an expression qual": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a = 3 and length(e.b) > 1",
        [
            "Nested Loop Left Join  (cost=0.28..30.80 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "        Filter: ((a = 3) AND (length(b) > 1))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise: a plain comparison of the preserved side beside
    # the key's constant, planned as joined rows (the narrow path takes no
    # `<>`).
    "a left join's fixed outer key beside a comparison of the preserved side": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a = 3 and e.b <> 'x'",
        [
            "Nested Loop Left Join  (cost=0.28..28.30 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((b <> 'x'::text) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # A private PostgreSQL 15.20 cluster: a preserved side a range cuts to
    # two rows is the outer of a nested loop into the nullable side's
    # primary key, parameterised by the outer key.
    "a left join's preserved side cut to a few rows probes the nullable index": (
        "RP-1317:fixed",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.28..34.10 rows=2 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1317, and found
    # while working it).
    "a right join's preserved side cut to a few rows probes the nullable index": (
        "RP-1317:fixed",
        _LEFT_PROBES,
        "explain select k.b, e.b from k right join e on e.a = k.a where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.28..34.10 rows=2 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "a left join's preserved index range probes the nullable index": (
        "RP-1317:fixed",
        _LEFT_PROBES,
        "explain select k.b, big.b from k left join big on k.a = big.a where k.a < 3",
        [
            "Nested Loop Left Join  (cost=0.56..24.92 rows=2 width=6)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.31 rows=2 width=7)",
            "        Index Cond: (a < 3)",
            "  ->  Index Scan using big_pkey on big  (cost=0.29..8.30 rows=1 width=7)",
            "        Index Cond: (a = k.a)",
        ],
    ),
    "a left join's nullable restriction filters the probed index": (
        "RP-1317:fixed",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a = k.a and k.b = 'v1' where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.28..34.25 rows=2 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
            "        Filter: (b = 'v1'::text)",
        ],
    ),
    "an aggregate over a left join probing the nullable index": (
        "RP-1317:fixed",
        _LEFT_PROBES,
        "explain select count(k.b) from e left join k on e.a = k.a where e.a < 3",
        [
            "Aggregate  (cost=34.11..34.12 rows=1 width=8)",
            "  ->  Nested Loop Left Join  (cost=0.28..34.10 rows=2 width=3)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=4)",
            "              Filter: (a < 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = e.a)",
        ],
    ),
    "a left join's preserved side of four rows is still hashed": (
        "RP-1317:fixed",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a < 5",
        [
            "Hash Right Join  (cost=17.55..36.34 rows=4 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=4 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=4 width=7)",
            "              Filter: (a < 5)",
        ],
    ),
    "a left join's plain nested loop over a tiny keyed side": (
        "RP-1613:fixed",
        _LEFT_PROBES,
        "explain select t.b, t2.b from t left join t2 on t2.a = t.a where t.a < 2",
        [
            "Nested Loop Left Join  (cost=0.00..2.10 rows=1 width=4)",
            "  Join Filter: (t2.a = t.a)",
            "  ->  Seq Scan on t  (cost=0.00..1.04 rows=1 width=6)",
            "        Filter: (a < 2)",
            "  ->  Seq Scan on t2  (cost=0.00..1.03 rows=3 width=6)",
        ],
    ),
    "a left join's plain nested loop over a tiny side with no index": (
        "RP-1613:fixed",
        _LEFT_PROBES,
        "explain select t.b, u.b from t left join u on t.a = u.a where t.a < 2",
        [
            "Nested Loop Left Join  (cost=0.00..2.10 rows=1 width=4)",
            "  Join Filter: (t.a = u.a)",
            "  ->  Seq Scan on t  (cost=0.00..1.04 rows=1 width=6)",
            "        Filter: (a < 2)",
            "  ->  Seq Scan on u  (cost=0.00..1.03 rows=3 width=6)",
        ],
    ),
    "a left join's materialized nested loop over a tiny keyed side": (
        "RP-1613:fixed",
        _LEFT_PROBES,
        "explain select e.b, t2.b from e left join t2 on e.a = t2.a where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.00..18.63 rows=2 width=5)",
            "  Join Filter: (e.a = t2.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Materialize  (cost=0.00..1.04 rows=3 width=6)",
            "        ->  Seq Scan on t2  (cost=0.00..1.03 rows=3 width=6)",
        ],
    ),
    "verbose of a left join's plain nested loop": (
        "RP-1613:fixed",
        _LEFT_PROBES,
        "explain (verbose) select t.b, t2.b from t left join t2 on t2.a = t.a where t.a < 2",
        [
            "Nested Loop Left Join  (cost=0.00..2.10 rows=1 width=4)",
            "  Output: t.b, t2.b",
            "  Inner Unique: true",
            "  Join Filter: (t2.a = t.a)",
            "  ->  Seq Scan on public.t  (cost=0.00..1.04 rows=1 width=6)",
            "        Output: t.a, t.b",
            "        Filter: (t.a < 2)",
            "  ->  Seq Scan on public.t2  (cost=0.00..1.03 rows=3 width=6)",
            "        Output: t2.a, t2.b",
        ],
    ),
    "verbose of a nested loop whose outer reads an index range": (
        "RP-1614:fixed",
        _LEFT_PROBES,
        "explain (verbose) select k.b, big.b from k join big on k.a = big.a"
        " where k.a < 3 and k.b = 'v1'",
        [
            "Nested Loop  (cost=0.56..16.62 rows=1 width=6)",
            "  Output: k.b, big.b",
            "  Inner Unique: true",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.32 rows=1 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a < 3)",
            "        Filter: (k.b = 'v1'::text)",
            "  ->  Index Scan using big_pkey on public.big  (cost=0.29..8.30 rows=1 width=7)",
            "        Output: big.a, big.b",
            "        Index Cond: (big.a = k.a)",
        ],
    ),
    "verbose of a left join whose outer reads an index range": (
        "RP-1614:fixed",
        _LEFT_PROBES,
        "explain (verbose) select k.b, big.b from k left join big on k.a = big.a where k.a < 3",
        [
            "Nested Loop Left Join  (cost=0.56..24.92 rows=2 width=6)",
            "  Output: k.b, big.b",
            "  Inner Unique: true",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.31 rows=2 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a < 3)",
            "  ->  Index Scan using big_pkey on public.big  (cost=0.29..8.30 rows=1 width=7)",
            "        Output: big.a, big.b",
            "        Index Cond: (big.a = k.a)",
        ],
    ),
    "verbose of a right join probing the nullable index": (
        "RP-1614:fixed",
        _LEFT_PROBES,
        "explain (verbose) select k.b, e.b from k right join e on e.a = k.a where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.28..34.10 rows=2 width=6)",
            "  Output: k.b, e.b",
            "  Inner Unique: true",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=2 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a < 3)",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.29 rows=1 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = e.a)",
        ],
    ),
    "a left join probing the nullable index beside a join filter": (
        "RP-1615",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a = k.a and k.b <> e.b where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.28..34.11 rows=2 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
            "        Filter: (b <> e.b)",
        ],
    ),
    "a left join probing the nullable index beside a second equality": (
        "RP-1615",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a = k.a and e.b = k.b where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.28..34.11 rows=2 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
            "        Filter: (e.b = b)",
        ],
    ),
    "a left join probing the nullable index by an expression": (
        "RP-1615",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a + 1 = k.a where e.a < 3",
        [
            "Nested Loop Left Join  (cost=0.28..34.11 rows=2 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = (e.a + 1))",
        ],
    ),
    "a left join probing the nullable index under its is null filter": (
        "RP-1615",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a < 3 and k.b is null",
        [
            "Nested Loop Left Join  (cost=0.28..34.10 rows=1 width=6)",
            "  Filter: (k.b IS NULL)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "a left join probing the nullable index under a sort": (
        "RP-1615",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a < 3 order by e.a",
        [
            "Sort  (cost=34.11..34.12 rows=2 width=10)",
            "  Sort Key: e.a",
            "  ->  Nested Loop Left Join  (cost=0.28..34.10 rows=2 width=10)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "              Filter: (a < 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = e.a)",
        ],
    ),
    "a left join probing the nullable index under a limit": (
        "RP-1615",
        _LEFT_PROBES,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a < 3 limit 1",
        [
            "Limit  (cost=0.28..17.19 rows=1 width=6)",
            "  ->  Nested Loop Left Join  (cost=0.28..34.10 rows=2 width=6)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "              Filter: (a < 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = e.a)",
        ],
    ),
    "a left join probing the nullable index through a memoize": (
        "RP-1615",
        _LEFT_PROBES,
        "explain select m.b, big.b from m left join big on m.a = big.a",
        [
            "Nested Loop Left Join  (cost=0.30..50.77 rows=1000 width=7)",
            "  ->  Seq Scan on m  (cost=0.00..16.00 rows=1000 width=8)",
            "  ->  Memoize  (cost=0.30..0.90 rows=1 width=7)",
            "        Cache Key: m.a",
            "        Cache Mode: logical",
            "        ->  Index Scan using big_pkey on big  (cost=0.29..0.89 rows=1 width=7)",
            "              Index Cond: (a = m.a)",
        ],
    ),
    "a left join probing a repeated index by a bitmap": (
        "RP-1616",
        _LEFT_PROBES,
        "explain select e.b, ix.b from e left join ix on e.a = ix.a where e.b is null",
        [
            "Nested Loop Left Join  (cost=4.35..25.58 rows=1 width=7)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1 width=7)",
            "        Filter: (b IS NULL)",
            "  ->  Bitmap Heap Scan on ix  (cost=4.35..10.48 rows=10 width=8)",
            "        Recheck Cond: (e.a = a)",
            "        ->  Bitmap Index Scan on ix_a  (cost=0.00..4.35 rows=10 width=0)",
            "              Index Cond: (a = e.a)",
        ],
    ),
    "rows of a merge right join put null keys last": (
        "RP-1617",
        _LEFT_PROBES,
        "select n.b, k.b from n left join k on n.a = k.a",
        [
            "x2",
            "x4",
            "x6",
            "x8",
            "x10",
            "x12",
            "x14",
            "x16",
            "x18",
            "x20",
            "x11",
            "x3",
            "x5",
            "x7",
            "x9",
            "x1",
            "x13",
            "x15",
            "x17",
            "x19",
        ],
    ),
    "rows of a hash right join into a repeated index alternate": (
        "RP-1617",
        _LEFT_PROBES,
        "select e.b, ix.b from e left join ix on e.a = ix.a where e.a < 3",
        [
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
            "v1",
            "v2",
        ],
    ),
    "a left join's fixed outer key into an unindexed inner": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select e.b, k.b from k left join e on e.a = k.a where k.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1149): the fixed
    # outer key's Nested Loop Left Join over a nullable side the constant
    # leaves many rows of, sequentially scanned, and over many outer rows a
    # Materialize of a non-unique or unindexed inner.
    "a left join's fixed outer key over many inner rows": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select e.b, m.b from e left join m on e.a = m.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.00..37.25 rows=100 width=7)",
            "  Join Filter: (e.a = m.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
        ],
    ),
    "a left join's fixed outer key over many outer rows materializes a non-unique inner": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
            "create table n (a int, b text)",
            "create index n_a on n (a)",
            "insert into n select g, 'v' || g from generate_series(1, 1000) g",
            "analyze n",
        ],
        "explain select m.b, n.b from m left join n on m.a = n.a where m.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..28.29 rows=100 width=8)",
            "  Join Filter: (m.a = n.a)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Materialize  (cost=0.28..8.30 rows=1 width=8)",
            "        ->  Index Scan using n_a on n  (cost=0.28..8.29 rows=1 width=8)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key over many outer rows materializes an unindexed inner": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
            "create table u (a int, b text)",
            "insert into u select g, 'v' || g from generate_series(1, 1000) g",
            "analyze u",
        ],
        "explain select m.b, u.b from m left join u on m.a = u.a where m.a = 3",
        [
            "Nested Loop Left Join  (cost=0.00..38.50 rows=100 width=8)",
            "  Join Filter: (m.a = u.a)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Materialize  (cost=0.00..18.50 rows=1 width=8)",
            "        ->  Seq Scan on u  (cost=0.00..18.50 rows=1 width=8)",
            "              Filter: (a = 3)",
        ],
    ),
    # Measured likewise: a nullable side the constant leaves ten rows of is
    # read by a Bitmap Heap Scan under the loop.
    "a left join's fixed outer key into a bitmap heap scan": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table t (a int, b text)",
            "insert into t select g % 1000, 'v' || g from generate_series(1, 10000) g",
            "create index t_a on t (a)",
            "analyze t",
        ],
        "explain select e.b, t.b from e left join t on e.a = t.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=4.36..49.20 rows=10 width=8)",
            "  Join Filter: (e.a = t.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Bitmap Heap Scan on t  (cost=4.36..31.58 rows=10 width=9)",
            "        Recheck Cond: (a = 3)",
            "        ->  Bitmap Index Scan on t_a  (cost=0.00..4.36 rows=10 width=0)",
            "              Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise (RP-1149): the bitmap scan hashed, as the preserved
    # side (its constant written first, too) and under select star.
    "a left join's fixed outer key hashes a bitmap heap scan": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
            "create table t (a int, b text)",
            "insert into t select g % 1000, 'v' || g from generate_series(1, 10000) g",
            "create index t_a on t (a)",
            "analyze t",
        ],
        "explain select * from m left join t on m.a = t.a where m.a = 3",
        [
            "Hash Left Join  (cost=31.70..61.70 rows=1000 width=17)",
            "  Hash Cond: (m.a = t.a)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=31.58..31.58 rows=10 width=9)",
            "        ->  Bitmap Heap Scan on t  (cost=4.36..31.58 rows=10 width=9)",
            "              Recheck Cond: (a = 3)",
            "              ->  Bitmap Index Scan on t_a  (cost=0.00..4.36 rows=10 width=0)",
            "                    Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key read by a bitmap heap scan": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table t (a int, b text)",
            "insert into t select g % 1000, 'v' || g from generate_series(1, 10000) g",
            "create index t_a on t (a)",
            "analyze t",
        ],
        "explain select * from t left join e on e.a = t.a where t.a = 3",
        [
            "Nested Loop Left Join  (cost=4.36..49.23 rows=10 width=16)",
            "  Join Filter: (e.a = t.a)",
            "  ->  Bitmap Heap Scan on t  (cost=4.36..31.58 rows=10 width=9)",
            "        Recheck Cond: (a = 3)",
            "        ->  Bitmap Index Scan on t_a  (cost=0.00..4.36 rows=10 width=0)",
            "              Index Cond: (a = 3)",
            "  ->  Materialize  (cost=0.00..17.50 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
        ],
    ),
    "a left join's fixed outer key written constant first over a bitmap heap scan": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table c (a int, b text, d int)",
            "insert into c select g % 100, 'v' || (g % 10), g from generate_series(1, 5000) g",
            "create index c_ab on c (a, b)",
            "analyze c",
        ],
        "explain select * from c left join e on e.a = c.a where 3 = c.a",
        [
            "Nested Loop Left Join  (cost=4.67..52.01 rows=50 width=18)",
            "  Join Filter: (e.a = c.a)",
            "  ->  Bitmap Heap Scan on c  (cost=4.67..33.75 rows=50 width=11)",
            "        Recheck Cond: (3 = a)",
            "        ->  Bitmap Index Scan on c_ab  (cost=0.00..4.66 rows=50 width=0)",
            "              Index Cond: (a = 3)",
            "  ->  Materialize  (cost=0.00..17.50 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
        ],
    ),
    # Measured likewise: the generated equality is in the index's column
    # order, an inner side its index holds is read index-only, another
    # restriction of the key is no constant, and a null test scales the
    # rows of a hash join.
    "a left join's fixed outer key leads a two-column index": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table c (a int, b text, d int)",
            "insert into c select g % 100, 'v' || (g % 10), g from generate_series(1, 5000) g",
            "create index c_ab on c (a, b)",
            "analyze c",
        ],
        "explain select * from e left join c on e.a = c.a and c.b = 'v3' where e.a = 3",
        [
            "Nested Loop Left Join  (cost=4.33..35.63 rows=5 width=18)",
            "  Join Filter: (e.a = c.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Bitmap Heap Scan on c  (cost=4.33..18.07 rows=5 width=11)",
            "        Recheck Cond: ((a = 3) AND (b = 'v3'::text))",
            "        ->  Bitmap Index Scan on c_ab  (cost=0.00..4.33 rows=5 width=0)",
            "              Index Cond: ((a = 3) AND (b = 'v3'::text))",
        ],
    ),
    "a left join's fixed outer key into an index only scan": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select e.b, k.a from e left join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=7)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a bound on it": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.a = 3 and e.a < 10",
        [
            "Nested Loop Left Join  (cost=0.28..28.30 rows=1 width=14)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((a < 10) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside an in list on it": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.a = 3 and e.a in (3, 4)",
        [
            "Nested Loop Left Join  (cost=0.28..28.30 rows=1 width=14)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((a = ANY ('{3,4}'::integer[])) AND (a = 3))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key hashed beside a test of the nullable side": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
            "create table x (a int, b text, c int)",
            "insert into x select g % 50, 'v' || (g % 10),"
            " case when g % 3 = 0 then null else g end from generate_series(1, 1000) g",
            "analyze x",
        ],
        "explain select * from m left join x on m.a = x.a where m.a = 3 and x.c is null",
        [
            "Hash Left Join  (cost=18.75..60.00 rows=666 width=19)",
            "  Hash Cond: (m.a = x.a)",
            "  Filter: (x.c IS NULL)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=18.50..18.50 rows=20 width=11)",
            "        ->  Seq Scan on x  (cost=0.00..18.50 rows=20 width=11)",
            "              Filter: (a = 3)",
        ],
    ),
    "a left join's fixed outer key under an order by limit": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.a = 3 order by e.b limit 1",
        [
            "Limit  (cost=25.81..25.82 rows=1 width=14)",
            "  ->  Sort  (cost=25.81..25.82 rows=1 width=14)",
            "        Sort Key: e.b",
            "        ->  Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=14)",
            "              Join Filter: (e.a = k.a)",
            "              ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "                    Filter: (a = 3)",
            "              ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "                    Index Cond: (a = 3)",
        ],
    ),
    "a plain aggregate over a left join's fixed outer key": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table t (a int, b text)",
            "insert into t select g % 1000, 'v' || g from generate_series(1, 10000) g",
            "create index t_a on t (a)",
            "analyze t",
        ],
        "explain select count(t.b) from e left join t on e.a = t.a where e.a = 3",
        [
            "Aggregate  (cost=49.23..49.24 rows=1 width=8)",
            "  ->  Nested Loop Left Join  (cost=4.36..49.20 rows=10 width=5)",
            "        Join Filter: (e.a = t.a)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
            "              Filter: (a = 3)",
            "        ->  Bitmap Heap Scan on t  (cost=4.36..31.58 rows=10 width=9)",
            "              Recheck Cond: (a = 3)",
            "              ->  Bitmap Index Scan on t_a  (cost=0.00..4.36 rows=10 width=0)",
            "                    Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key filters a bitmap of another column": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table sd (a int, b text, d int)",
            "insert into sd select g % 5, 'v' || (g % 10), g % 1000"
            " from generate_series(1, 10000) g",
            "create index sd_d on sd (d)",
            "analyze sd",
        ],
        "explain select * from e left join sd on e.a = sd.a and sd.d = 7 where e.a = 3",
        [
            "Nested Loop Left Join  (cost=4.36..49.24 rows=2 width=18)",
            "  Join Filter: (e.a = sd.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Bitmap Heap Scan on sd  (cost=4.36..31.72 rows=2 width=11)",
            "        Recheck Cond: (d = 7)",
            "        Filter: (a = 3)",
            "        ->  Bitmap Index Scan on sd_d  (cost=0.00..4.36 rows=10 width=0)",
            "              Index Cond: (d = 7)",
        ],
    ),
    # VERBOSE's lists and prefixed quals over the same plans.
    "verbose of a left join's fixed outer key": (
        "RP-1149:fixed",
        _ANALYSED,
        "explain (verbose) select * from e left join k on e.a = k.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Inner Unique: true",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=1 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a = 3)",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.29 rows=1 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = 3)",
        ],
    ),
    "verbose of a left join's fixed outer key written constant first over a bitmap heap scan": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table c (a int, b text, d int)",
            "insert into c select g % 100, 'v' || (g % 10), g from generate_series(1, 5000) g",
            "create index c_ab on c (a, b)",
            "analyze c",
        ],
        "explain (verbose) select * from c left join e on e.a = c.a where 3 = c.a",
        [
            "Nested Loop Left Join  (cost=4.67..52.01 rows=50 width=18)",
            "  Output: c.a, c.b, c.d, e.a, e.b",
            "  Join Filter: (e.a = c.a)",
            "  ->  Bitmap Heap Scan on public.c  (cost=4.67..33.75 rows=50 width=11)",
            "        Output: c.a, c.b, c.d",
            "        Recheck Cond: (3 = c.a)",
            "        ->  Bitmap Index Scan on c_ab  (cost=0.00..4.66 rows=50 width=0)",
            "              Index Cond: (c.a = 3)",
            "  ->  Materialize  (cost=0.00..17.50 rows=1 width=7)",
            "        Output: e.a, e.b",
            "        ->  Seq Scan on public.e  (cost=0.00..17.50 rows=1 width=7)",
            "              Output: e.a, e.b",
            "              Filter: (e.a = 3)",
        ],
    ),
    "verbose of a left join's fixed outer key hashed": (
        "RP-1149:fixed",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain (verbose) select * from m left join m m2 on m.a = m2.a where m.a = 3",
        [
            "Hash Left Join  (cost=19.75..151.00 rows=10000 width=16)",
            "  Output: m.a, m.b, m2.a, m2.b",
            "  Hash Cond: (m.a = m2.a)",
            "  ->  Seq Scan on public.m  (cost=0.00..18.50 rows=100 width=8)",
            "        Output: m.a, m.b",
            "        Filter: (m.a = 3)",
            "  ->  Hash  (cost=18.50..18.50 rows=100 width=8)",
            "        Output: m2.a, m2.b",
            "        ->  Seq Scan on public.m m2  (cost=0.00..18.50 rows=100 width=8)",
            "              Output: m2.a, m2.b",
            "              Filter: (m2.a = 3)",
        ],
    ),
    # Found while working RP-1149: a varchar key's constant, printed
    # `((a)::text = ...)`, filtered one scan and not the other.
    "a left join's fixed varchar outer key filters both scans": (
        "RP-1496:fixed",
        _ANALYSED
        + [
            "create table ov (a varchar(10), b text)",
            "insert into ov select 'v' || g, 'v' || g from generate_series(1, 1000) g",
            "create table iv (a varchar(10), b text)",
            "insert into iv select 'v' || g, 'v' || g from generate_series(1, 1000) g",
            "analyze ov",
            "analyze iv",
        ],
        "explain select ov.b, iv.b from ov left join iv on iv.a = ov.a where ov.a = 'v3'",
        [
            "Nested Loop Left Join  (cost=0.00..37.01 rows=1 width=8)",
            "  Join Filter: ((iv.a)::text = (ov.a)::text)",
            "  ->  Seq Scan on ov  (cost=0.00..18.50 rows=1 width=8)",
            "        Filter: ((a)::text = 'v3'::text)",
            "  ->  Seq Scan on iv  (cost=0.00..18.50 rows=1 width=8)",
            "        Filter: ((a)::text = 'v3'::text)",
        ],
    ),
    "a class constant on a varchar key filters both scans": (
        "RP-1496:fixed",
        _ANALYSED
        + [
            "create table ov (a varchar(10), b text)",
            "insert into ov select 'v' || g, 'v' || g from generate_series(1, 1000) g",
            "create table iv (a varchar(10), b text)",
            "insert into iv select 'v' || g, 'v' || g from generate_series(1, 1000) g",
            "analyze ov",
            "analyze iv",
        ],
        "explain select * from ov join iv on iv.a = ov.a where ov.a = 'v3'",
        [
            "Nested Loop  (cost=0.00..37.01 rows=1 width=16)",
            "  ->  Seq Scan on ov  (cost=0.00..18.50 rows=1 width=8)",
            "        Filter: ((a)::text = 'v3'::text)",
            "  ->  Seq Scan on iv  (cost=0.00..18.50 rows=1 width=8)",
            "        Filter: ((a)::text = 'v3'::text)",
        ],
    ),
    # Found while working RP-1149: an inner join's class constant read by a
    # Bitmap Heap Scan.
    "a class constant join into a bitmap heap scan": (
        "RP-1497:fixed",
        _ANALYSED
        + [
            "create table t (a int, b text)",
            "insert into t select g % 1000, 'v' || g from generate_series(1, 10000) g",
            "create index t_a on t (a)",
            "analyze t",
        ],
        "explain select * from e join t on e.a = t.a where e.a = 3",
        [
            "Nested Loop  (cost=4.36..49.18 rows=10 width=16)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Bitmap Heap Scan on t  (cost=4.36..31.58 rows=10 width=9)",
            "        Recheck Cond: (a = 3)",
            "        ->  Bitmap Index Scan on t_a  (cost=0.00..4.36 rows=10 width=0)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "verbose of a class constant join into a bitmap heap scan": (
        "RP-1497:fixed",
        _ANALYSED
        + [
            "create table t (a int, b text)",
            "insert into t select g % 1000, 'v' || g from generate_series(1, 10000) g",
            "create index t_a on t (a)",
            "analyze t",
        ],
        "explain (verbose) select * from e join t on e.a = t.a where e.a = 3",
        [
            "Nested Loop  (cost=4.36..49.18 rows=10 width=16)",
            "  Output: e.a, e.b, t.a, t.b",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=1 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a = 3)",
            "  ->  Bitmap Heap Scan on public.t  (cost=4.36..31.58 rows=10 width=9)",
            "        Output: t.a, t.b",
            "        Recheck Cond: (t.a = 3)",
            "        ->  Bitmap Index Scan on t_a  (cost=0.00..4.36 rows=10 width=0)",
            "              Index Cond: (t.a = 3)",
        ],
    ),
    # Found while working RP-1149, measured likewise: what still leaves such
    # a join unpriced.
    "a left join's fixed outer key beside a second equality": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b = k.b where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.81 rows=1 width=14)",
            "  Join Filter: ((e.a = k.a) AND (e.b = k.b))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a join filter": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b < k.b where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.81 rows=1 width=14)",
            "  Join Filter: ((e.b < k.b) AND (e.a = k.a))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "an anti join's fixed outer key": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.a = 3 and k.a is null",
        [
            "Nested Loop Anti Join  (cost=0.28..25.80 rows=1 width=14)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key of another type": (
        "RP-1495",
        _ANALYSED
        + [
            "create table ib (a bigint primary key, b text)",
            "insert into ib select g, 'v' || g from generate_series(1, 1000) g",
            "analyze ib",
        ],
        "explain select * from e left join ib on ib.a = e.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=19)",
            "  Join Filter: (ib.a = e.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using ib_pkey on ib  (cost=0.28..8.29 rows=1 width=12)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's outer key fixed to two constants": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.a = 3 and e.a = 4",
        [
            "Result  (cost=0.00..0.00 rows=0 width=14)",
            "  One-Time Filter: false",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster while working RP-1495.
    "a left join's fixed outer key beside a second equality written first": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.b = k.b and e.a = k.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.81 rows=1 width=14)",
            "  Join Filter: ((e.a = k.a) AND (e.b = k.b))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a second equality hashes many outer rows": (
        "RP-1495",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select * from m left join k on m.a = k.a and m.b = k.b where m.a = 3",
        [
            "Hash Left Join  (cost=8.31..27.33 rows=100 width=15)",
            "  Hash Cond: ((m.a = k.a) AND (m.b = k.b))",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=8.29..8.29 rows=1 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a second equality hashes the preserved side": (
        "RP-1495",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select * from e left join m on e.a = m.a and e.b = m.b where e.a = 3",
        [
            "Hash Right Join  (cost=17.52..36.78 rows=1 width=15)",
            "  Hash Cond: ((m.a = e.a) AND (m.b = e.b))",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=17.50..17.50 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
        ],
    ),
    "a left join's fixed outer key leads the two equalities after it": (
        "RP-1495",
        _ANALYSED
        + [
            "create table t (a int, b int, c int)",
            "create table u (a int, b int, c int)",
            "insert into t select g, g % 10, g % 100 from generate_series(1, 1000) g",
            "insert into u select g, g % 10, g % 100 from generate_series(1, 1000) g",
            "analyze t",
            "analyze u",
        ],
        "explain select * from t left join u on t.c = u.c and t.b = u.b and t.a = u.a"
        " where t.a = 3",
        [
            "Nested Loop Left Join  (cost=0.00..37.02 rows=1 width=24)",
            "  Join Filter: ((t.a = u.a) AND (t.c = u.c) AND (t.b = u.b))",
            "  ->  Seq Scan on t  (cost=0.00..18.50 rows=1 width=12)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on u  (cost=0.00..18.50 rows=1 width=12)",
            "        Filter: (a = 3)",
        ],
    ),
    "a left join's fixed outer key between a join filter and an equality": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b = k.b and e.b < k.b"
        " where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.81 rows=1 width=14)",
            "  Join Filter: ((e.b < k.b) AND (e.a = k.a) AND (e.b = k.b))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key before a costlier join filter": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b < k.b || 'x' where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.81 rows=1 width=14)",
            "  Join Filter: ((e.a = k.a) AND (e.b < (k.b || 'x'::text)))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a join filter over many rows": (
        "RP-1495",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select * from m left join m m2 on m.a = m2.a and m.b < m2.b where m.a = 3",
        [
            "Hash Left Join  (cost=19.75..176.00 rows=3333 width=16)",
            "  Hash Cond: (m.a = m2.a)",
            "  Join Filter: (m.b < m2.b)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=18.50..18.50 rows=100 width=8)",
            "        ->  Seq Scan on m m2  (cost=0.00..18.50 rows=100 width=8)",
            "              Filter: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a join filter hashes one inner row": (
        "RP-1495",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select * from m left join k on m.a = k.a and m.b < k.b where m.a = 3",
        [
            "Hash Left Join  (cost=8.30..27.52 rows=100 width=15)",
            "  Hash Cond: (m.a = k.a)",
            "  Join Filter: (m.b < k.b)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=8.29..8.29 rows=1 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a not-equal join filter": (
        "RP-1495",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select * from m left join m m2 on m.a = m2.a and m.b <> m2.b where m.a = 3",
        [
            "Hash Left Join  (cost=19.75..176.00 rows=9990 width=16)",
            "  Hash Cond: (m.a = m2.a)",
            "  Join Filter: (m.b <> m2.b)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=18.50..18.50 rows=100 width=8)",
            "        ->  Seq Scan on m m2  (cost=0.00..18.50 rows=100 width=8)",
            "              Filter: (a = 3)",
        ],
    ),
    "an anti join's fixed outer key into an index only scan": (
        "RP-1495",
        _ANALYSED,
        "explain select e.b from e left join k on e.a = k.a where e.a = 3 and k.a is null",
        [
            "Nested Loop Anti Join  (cost=0.28..25.80 rows=1 width=3)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "an anti join's fixed outer key over many inner rows": (
        "RP-1495",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select * from e left join m on e.a = m.a where e.a = 3 and m.a is null",
        [
            "Nested Loop Anti Join  (cost=0.00..36.02 rows=1 width=15)",
            "  Join Filter: (e.a = m.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
        ],
    ),
    "an anti join's fixed outer key over many rows is hashed": (
        "RP-1495",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "explain select * from m left join m m2 on m.a = m2.a where m.a = 3 and m2.a is null",
        [
            "Hash Anti Join  (cost=19.75..38.75 rows=1 width=16)",
            "  Hash Cond: (m.a = m2.a)",
            "  ->  Seq Scan on m  (cost=0.00..18.50 rows=100 width=8)",
            "        Filter: (a = 3)",
            "  ->  Hash  (cost=18.50..18.50 rows=100 width=8)",
            "        ->  Seq Scan on m m2  (cost=0.00..18.50 rows=100 width=8)",
            "              Filter: (a = 3)",
        ],
    ),
    "an anti join's fixed outer key beside a second equality": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b = k.b where e.a = 3"
        " and k.a is null",
        [
            "Nested Loop Anti Join  (cost=0.28..25.81 rows=1 width=14)",
            "  Join Filter: ((e.a = k.a) AND (e.b = k.b))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "an anti join's fixed outer key beside a join filter": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b < k.b where e.a = 3"
        " and k.a is null",
        [
            "Nested Loop Anti Join  (cost=0.28..25.81 rows=1 width=14)",
            "  Join Filter: ((e.b < k.b) AND (e.a = k.a))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed bigint outer key and an int inner one": (
        "RP-1495",
        _ANALYSED
        + [
            "create table ib (a bigint primary key, b text)",
            "insert into ib select g, 'v' || g from generate_series(1, 1000) g",
            "analyze ib",
        ],
        "explain select * from ib left join k on ib.a = k.a where ib.a = 3",
        [
            "Nested Loop Left Join  (cost=0.55..16.60 rows=1 width=19)",
            "  Join Filter: (ib.a = k.a)",
            "  ->  Index Scan using ib_pkey on ib  (cost=0.28..8.29 rows=1 width=12)",
            "        Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed outer key of another type in a short select list": (
        "RP-1495",
        _ANALYSED
        + [
            "create table ib (a bigint primary key, b text)",
            "insert into ib select g, 'v' || g from generate_series(1, 1000) g",
            "analyze ib",
        ],
        "explain select e.b, ib.b from e left join ib on e.a = ib.a where e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=7)",
            "  Join Filter: (e.a = ib.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using ib_pkey on ib  (cost=0.28..8.29 rows=1 width=12)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "two constants on a right join's preserved side": (
        "RP-1495",
        _ANALYSED,
        "explain select * from k right join e on e.a = k.a where e.a = 3 and e.a = 4",
        [
            "Result  (cost=0.00..0.00 rows=0 width=14)",
            "  One-Time Filter: false",
        ],
    ),
    "two constants across a left join's preserved pair": (
        "RP-1495",
        _ANALYSED,
        "explain select * from (e join e e2 on e.a = e2.a) left join k on e.a = k.a"
        " where e.a = 3 and e2.a = 4",
        [
            "Result  (cost=0.00..0.00 rows=0 width=21)",
            "  One-Time Filter: false",
        ],
    ),
    "two constants on a full join's proven side": (
        "RP-1495",
        _ANALYSED,
        "explain select * from e full join k on e.a = k.a where e.b = 'x' and e.b = 'y'",
        [
            "Result  (cost=0.00..0.00 rows=0 width=14)",
            "  One-Time Filter: false",
        ],
    ),
    "a contradictory join of a short select list has its width": (
        "RP-1600",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 and e.a = 4",
        [
            "Result  (cost=0.00..0.00 rows=0 width=6)",
            "  One-Time Filter: false",
        ],
    ),
    "a sort over a contradictory join is priced": (
        "RP-1600",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where e.a = 3 and e.a = 4 order by e.b",
        [
            "Sort  (cost=0.01..0.02 rows=0 width=14)",
            "  Sort Key: e.b",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=14)",
            "        One-Time Filter: false",
        ],
    ),
    "a limit over a contradictory join is priced": (
        "RP-1600",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.a = 3 and e.a = 4 limit 1",
        [
            "Limit  (cost=0.00..0.00 rows=1 width=14)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=14)",
            "        One-Time Filter: false",
        ],
    ),
    "a bigint constant past an integer is quoted": (
        "RP-1601",
        ["create table ty (a bigint, n numeric, s int2)"],
        "explain (costs off) select * from ty where a = 5000000000",
        [
            "Seq Scan on ty",
            "  Filter: (a = '5000000000'::bigint)",
        ],
    ),
    "typed constants written as strings are quoted": (
        "RP-1601",
        ["create table ty (a bigint, n numeric, s int2)"],
        "explain (costs off) select * from ty where a = '3' and n = '4' and s = '5'",
        [
            "Seq Scan on ty",
            "  Filter: ((a = '3'::bigint) AND (n = '4'::numeric) AND (s = '5'::smallint))",
        ],
    ),
    "a left join's fixed outer key beside another fixed one": (
        "RP-1595",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b = k.b where e.a = 3"
        " and e.b = 'v3'",
        [
            "Nested Loop Left Join  (cost=0.28..28.31 rows=1 width=14)",
            "  Join Filter: ((e.a = k.a) AND (e.b = k.b))",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((a = 3) AND (b = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "        Filter: (b = 'v3'::text)",
        ],
    ),
    "a left join's fixed outer key joined to two inner columns": (
        "RP-1595",
        _ANALYSED
        + [
            "create table t (a int, b int, c int)",
            "create table u (a int, b int, c int)",
            "insert into t select g, g % 10, g % 100 from generate_series(1, 1000) g",
            "insert into u select g, g % 10, g % 100 from generate_series(1, 1000) g",
            "analyze t",
            "analyze u",
        ],
        "explain select * from t left join u on t.a = u.a and t.a = u.c where t.a = 3",
        [
            "Nested Loop Left Join  (cost=0.00..39.52 rows=1 width=24)",
            "  Join Filter: ((t.a = u.a) AND (t.a = u.c))",
            "  ->  Seq Scan on t  (cost=0.00..18.50 rows=1 width=12)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on u  (cost=0.00..21.00 rows=1 width=12)",
            "        Filter: ((a = 3) AND (c = 3))",
        ],
    ),
    "a left join's fixed outer key beside an indexed equality": (
        "RP-1595",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b = k.b where e.b = 'v3'",
        [
            "Hash Left Join  (cost=19.00..37.02 rows=100 width=14)",
            "  Hash Cond: ((e.b = k.b) AND (e.a = k.a))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = 'v3'::text)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    "a left join's fixed outer key beside an equality over many indexed rows": (
        "RP-1595",
        _ANALYSED
        + [
            "create table n (a int, b text)",
            "create index n_a on n (a)",
            "insert into n select g % 50, 'v' || (g % 10) from generate_series(1, 5000) g",
            "analyze n",
        ],
        "explain select * from e left join n on e.a = n.a and e.b = n.b where e.a = 3",
        [
            "Hash Right Join  (cost=22.57..47.67 rows=10 width=14)",
            "  Hash Cond: ((n.a = e.a) AND (n.b = e.b))",
            "  ->  Bitmap Heap Scan on n  (cost=5.06..29.31 rows=100 width=7)",
            "        Recheck Cond: (a = 3)",
            "        ->  Bitmap Index Scan on n_a  (cost=0.00..5.03 rows=100 width=0)",
            "              Index Cond: (a = 3)",
            "  ->  Hash  (cost=17.50..17.50 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
        ],
    ),
    "a left join's fixed outer key beside a join filter over many indexed rows": (
        "RP-1595",
        _ANALYSED
        + [
            "create table n (a int, b text)",
            "create index n_a on n (a)",
            "insert into n select g % 50, 'v' || (g % 10) from generate_series(1, 5000) g",
            "analyze n",
        ],
        "explain select * from e left join n on e.a = n.a and e.b < n.b where e.a = 3",
        [
            "Nested Loop Left Join  (cost=5.06..48.31 rows=33 width=14)",
            "  Join Filter: ((e.b < n.b) AND (e.a = n.a))",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Bitmap Heap Scan on n  (cost=5.06..29.31 rows=100 width=7)",
            "        Recheck Cond: (a = 3)",
            "        ->  Bitmap Index Scan on n_a  (cost=0.00..5.03 rows=100 width=0)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "an anti join's fixed outer key over many indexed rows": (
        "RP-1595",
        _ANALYSED
        + [
            "create table n (a int, b text)",
            "create index n_a on n (a)",
            "insert into n select g % 50, 'v' || (g % 10) from generate_series(1, 5000) g",
            "analyze n",
        ],
        "explain select * from e left join n on e.a = n.a where e.a = 3 and n.a is null",
        [
            "Nested Loop Anti Join  (cost=5.06..46.83 rows=1 width=14)",
            "  Join Filter: (e.a = n.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Bitmap Heap Scan on n  (cost=5.06..29.31 rows=100 width=7)",
            "        Recheck Cond: (a = 3)",
            "        ->  Bitmap Index Scan on n_a  (cost=0.00..5.03 rows=100 width=0)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a left join's fixed varchar outer key and a text inner one": (
        "RP-1595",
        _ANALYSED
        + [
            "create table vc (a varchar, b text)",
            "create table tx (a text, b text)",
            "insert into vc select 'v' || g, 'x' from generate_series(1, 1000) g",
            "insert into tx select 'v' || g, 'x' from generate_series(1, 1000) g",
            "analyze vc",
            "analyze tx",
        ],
        "explain select * from vc left join tx on vc.a = tx.a where vc.a = 'v3'",
        [
            "Nested Loop Left Join  (cost=0.00..35.01 rows=1 width=12)",
            "  Join Filter: ((vc.a)::text = tx.a)",
            "  ->  Seq Scan on vc  (cost=0.00..17.50 rows=1 width=6)",
            "        Filter: ((a)::text = 'v3'::text)",
            "  ->  Seq Scan on tx  (cost=0.00..17.50 rows=1 width=6)",
            "        Filter: (a = 'v3'::text)",
        ],
    ),
    "a left join's fixed outer key beside an equality under its order by": (
        "RP-1595",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and e.b = k.b where e.a = 3 order by e.b",
        [
            "Sort  (cost=25.82..25.82 rows=1 width=14)",
            "  Sort Key: e.b",
            "  ->  Nested Loop Left Join  (cost=0.28..25.81 rows=1 width=14)",
            "        Join Filter: ((e.a = k.a) AND (e.b = k.b))",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "a left join's contradictory on gates its priced nullable side": (
        "RP-1596",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a and k.a = 3 and k.a = 4",
        [
            "Hash Left Join  (cost=8.30..25.94 rows=1000 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.29..8.29 rows=1 width=7)",
            "        ->  Result  (cost=0.28..8.29 rows=1 width=7)",
            "              One-Time Filter: false",
            "              ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "                    Index Cond: (a = 3)",
        ],
    ),
    "a left join's nested pair is gated by its contradictory on": (
        "RP-1596",
        _ANALYSED,
        "explain (costs off) select * from e left join (k join k k2 on k.a = 3 and k.a"
        " = 4) on e.a = k.a",
        [
            "Hash Right Join",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Nested Loop",
            "        ->  Result",
            "              One-Time Filter: false",
            "              ->  Index Scan using k_pkey on k",
            "                    Index Cond: (a = 3)",
            "        ->  Seq Scan on k k2",
            "  ->  Hash",
            "        ->  Seq Scan on e",
        ],
    ),
    "a removed join's key is in a contradictory scan's width": (
        "RP-1597",
        _ANALYSED,
        "explain select e.b from e left join k on e.a = k.a where e.a = 3 and e.a = 4",
        [
            "Result  (cost=0.00..17.50 rows=1 width=3)",
            "  One-Time Filter: false",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
        ],
    ),
    "rows of a hash left join with a join filter come newest first": (
        "RP-1598",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "select (array_agg(m2.b))[1:3] from m left join m m2 on m.a = m2.a and m.b <"
        " m2.b where m.a = 3",
        [
            "['v993', 'v983', 'v973']",
        ],
    ),
    "rows of a hash left join with a not-equal filter come newest first": (
        "RP-1598",
        _ANALYSED
        + [
            "create table m (a int, b text)",
            "insert into m select g % 10, 'v' || g from generate_series(1, 1000) g",
            "analyze m",
        ],
        "select (array_agg(m2.b))[1:3] from m left join m m2 on m.a = m2.a and m.b <>"
        " m2.b where m.a = 3",
        [
            "['v993', 'v983', 'v973']",
        ],
    ),
    "a bigint column default prints as its type": (
        "RP-1599",
        ["create table ty (a bigint)", "alter table ty alter a set default 5000000000"],
        "select pg_get_expr(adbin, adrelid) from pg_attrdef",
        [
            "'5000000000'::bigint",
        ],
    ),
    "a smallint column default prints as its type": (
        "RP-1599",
        ["create table ty (a int2)", "alter table ty alter a set default '7'"],
        "select pg_get_expr(adbin, adrelid) from pg_attrdef",
        [
            "'7'::smallint",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: a WHERE equality
    # written twice is one member of its class, one qual on the scan.
    "a class constant written twice is costed once": (
        "RP-1150",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 and e.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise: the LEFT join's outer key, the constant written
    # twice beside the inner key's, and a column outside the join's class
    # are each one member of their class (`process_equivalence`), costed
    # and selected once (RP-1150).
    "a left join's class constant written twice is costed once": (
        "RP-1150",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a = 3 and e.a = 3",
        [
            "Nested Loop Left Join  (cost=0.28..25.80 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a class constant written twice beside the other key's": (
        "RP-1150",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a = 3 and k.a = 3 and e.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a left join's outer equality off the key written twice": (
        "RP-1150",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a"
        " where e.a = 3 and e.b = 'v3' and e.b = 'v3'",
        [
            "Nested Loop Left Join  (cost=0.28..28.30 rows=1 width=6)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((a = 3) AND (b = 'v3'::text))",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a hash join side's equality written twice": (
        "RP-1150",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.b = 'v3' and e.b = 'v3'",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: an ON equality
    # written twice is one class, one join clause (RP-1314).
    "a join's on equality written twice": (
        "RP-1314",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and e.a = k.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # RP-1314, measured on a private PostgreSQL 15.20 cluster: the repeat
    # commuted, beside another key, a join filter, a Sort, a third table,
    # under ANALYZE, and below an outer join's nullable side.
    "a join's on equality written twice, commuted": (
        "RP-1314",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and k.a = e.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join's on equality written twice around another": (
        "RP-1314",
        _REPEATED,
        "explain select e.b, f.b from e join f on e.a = f.a and e.b = f.b and e.a = f.a",
        [
            "Hash Join  (cost=30.00..53.50 rows=100 width=6)",
            "  Hash Cond: ((e.a = f.a) AND (e.b = f.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on f  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join's on equality written twice beside a join filter": (
        "RP-1314",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and e.a = k.a and e.b < k.b",
        [
            "Hash Join  (cost=27.50..45.12 rows=333 width=6)",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (e.b < k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join's on equality written twice under a sort": (
        "RP-1314",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and e.a = k.a order by e.b",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: e.b",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join's on equality written twice under analyze": (
        "RP-1314",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select e.b, k.b from e"
        " join k on e.a = k.a and e.a = k.a",
        [
            "Hash Join (actual rows=1000 loops=1)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 48kB",
            "        ->  Seq Scan on k (actual rows=1000 loops=1)",
        ],
    ),
    "a chain's on equalities written twice": (
        "RP-1314",
        _REPEATED,
        "explain (costs off) select e.b, k.b, f.b from e join k on e.a = k.a and e.a ="
        " k.a join f on f.a = k.a and f.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = f.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on f",
        ],
    ),
    "a nullable side's on equality written twice": (
        "RP-1314",
        _REPEATED,
        "explain (costs off) select e.b, k.b, f.b from e left join (k join f on f.a ="
        " k.a and f.a = k.a) on e.b = k.b",
        [
            "Hash Right Join",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Hash Join",
            "        Hash Cond: (f.a = k.a)",
            "        ->  Seq Scan on f",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e",
        ],
    ),
    "a reduced left join's on equality written twice": (
        "RP-1314",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a and e.a = k.a where k.b = 'v1'",
        [
            "Hash Join  (cost=18.75..36.39 rows=100 width=6)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # An outer join's ON makes no equivalence class: both are kept.
    "a left join's on equality written twice is two clauses": (
        "RP-1314",
        _REPEATED,
        "explain (costs off) select e.b, f.b from e left join f on e.a = f.a and e.a = f.a",
        [
            "Hash Left Join",
            "  Hash Cond: ((e.a = f.a) AND (e.a = f.a))",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on f",
        ],
    ),
    # An ON's equality the WHERE or a later ON repeats (RP-1417).
    "a where repeats its join's on equality": (
        "RP-1417",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where k.a = e.a and e.b = 'v1'",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a where repeats its left join's on equality": (
        "RP-1417",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.a = k.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a where repeats its on's equality to a constant": (
        "RP-1417",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and e.a = 3 where e.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a later on repeats an earlier one's equality": (
        "RP-1417",
        _REPEATED,
        "explain (costs off) select e.b, k.b, f.b from e join k on e.a = k.a join f on"
        " f.a = k.a and e.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = f.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on f",
        ],
    ),
    # An expression's equality written twice (RP-1630).
    "a join's expression equality written twice": (
        "RP-1630",
        _REPEATED,
        "explain select e.b, f.b from e join f on e.a = f.a + 1 and e.a = f.a + 1",
        [
            "Hash Join  (cost=27.50..57.50 rows=1000 width=6)",
            "  Hash Cond: ((f.a + 1) = e.a)",
            "  ->  Seq Scan on f  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join's expression equality repeated by its where": (
        "RP-1630",
        _REPEATED,
        "explain select e.b, f.b from e join f on e.b = f.b || 'x' where f.b || 'x' = e.b",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=6)",
            "  Merge Cond: (e.b = ((f.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=3)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=3)",
            "        Sort Key: ((f.b || 'x'::text))",
            "        ->  Seq Scan on f  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    # Found while working RP-1314, measured likewise.
    "a join on an xid hashes": (
        "RP-1631",
        _UNMERGEABLE,
        "explain (costs off) select 1 from x1 join x2 on x1.x = x2.x",
        [
            "Hash Join",
            "  Hash Cond: (x1.x = x2.x)",
            "  ->  Seq Scan on x1",
            "  ->  Hash",
            "        ->  Seq Scan on x2",
        ],
    ),
    "a join on a box is a nested loop": (
        "RP-1631",
        _UNMERGEABLE,
        "explain (costs off) select 1 from x1 join x2 on x1.b = x2.b",
        [
            "Nested Loop",
            "  Join Filter: (x1.b = x2.b)",
            "  ->  Seq Scan on x1",
            "  ->  Materialize",
            "        ->  Seq Scan on x2",
        ],
    ),
    "a column equal to itself is not null": (
        "RP-1632",
        _ANALYSED,
        "explain (costs off) select 1 from e where a = a",
        [
            "Seq Scan on e",
            "  Filter: (a IS NOT NULL)",
        ],
    ),
    "a left join on two hash clauses is priced": (
        "RP-1633",
        _REPEATED,
        "explain select e.b, f.b from e left join f on e.a = f.a and e.b = f.b",
        [
            "Hash Left Join  (cost=30.00..53.50 rows=1000 width=6)",
            "  Hash Cond: ((e.a = f.a) AND (e.b = f.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on f  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join's on equality written twice is priced": (
        "RP-1633",
        _REPEATED,
        "explain select e.b, f.b from e left join f on e.a = f.a and e.a = f.a",
        [
            "Hash Left Join  (cost=30.00..52.51 rows=1000 width=6)",
            "  Hash Cond: ((e.a = f.a) AND (e.a = f.a))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on f  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an update's from join is searched with its target": (
        "RP-1634",
        _REPEATED,
        "explain (costs off) update e set b = 'x' from k join f on k.a = f.a where e.a = k.a",
        [
            "Update on e",
            "  ->  Hash Join",
            "        Hash Cond: (k.a = f.a)",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
            "        ->  Hash",
            "              ->  Seq Scan on f",
        ],
    ),
    "an exists over a join is pulled up": (
        "RP-1635",
        _REPEATED,
        "explain (costs off) select e.b from e where exists (select 1 from k join f on"
        " k.a = f.a where k.b = e.b)",
        [
            "Hash Join",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  HashAggregate",
            "              Group Key: k.b",
            "              ->  Hash Join",
            "                    Hash Cond: (f.a = k.a)",
            "                    ->  Seq Scan on f",
            "                    ->  Hash",
            "                          ->  Seq Scan on k",
        ],
    ),
    "an on equality repeated by its bare name": (
        "RP-1638",
        _BARE,
        "explain select g.y, k.b from g join k on g.x = k.a and x = k.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "  Hash Cond: (g.x = k.a)",
            "  ->  Seq Scan on g  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an on's bare equality repeated by the where": (
        "RP-1638",
        _BARE,
        "explain select g.y, k.b from g join k on x = k.a where g.x = k.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "  Hash Cond: (g.x = k.a)",
            "  ->  Seq Scan on g  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # RP-1138 folds the repeat beside a class constant.
    "a join's on equality written twice beside a class constant": (
        "RP-1314",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a and e.a = k.a where e.a = 3",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise: a repeated range is two quals, as
    # `distribute_qual_to_rels` keeps any clause no class takes.
    "a range written twice is costed twice": (
        "RP-1150",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.a > 3 and e.a > 3",
        [
            "Hash Join  (cost=27.50..50.13 rows=997 width=6)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=997 width=7)",
            "        Filter: ((a > 3) AND (a > 3))",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an aggregate over a join's class constant": (
        "RP-1104",
        _ANALYSED,
        "explain (costs off) select count(*) from e join k on e.a = k.a where e.a = 3",
        [
            "Aggregate",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: AGG_PLAIN over the
    # Nested Loop, each aggregate's transition once a row (RP-1104).
    "an aggregate over a join's class constant is priced": (
        "RP-1104",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a where e.a = 3",
        [
            "Aggregate  (cost=25.80..25.82 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=0)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "an aggregate reading the inner side of a join's class constant is priced": (
        "RP-1104",
        _ANALYSED,
        "explain select count(*), max(k.b) from e join k on e.a = k.a where e.a = 3",
        [
            "Aggregate  (cost=25.81..25.82 rows=1 width=40)",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=3)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=4)",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 3)",
        ],
    ),
    "an aggregate over a join whose inner key the constant fixes": (
        "RP-1104",
        _ANALYSED,
        "explain (costs off) select count(*) from e join k on e.a = k.a where k.a = 3",
        [
            "Aggregate",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1104).
    "a group by over a join prints its key": (
        "RP-1151:fixed",
        _ANALYSED,
        "explain (costs off) select count(*) from e join k on e.a = k.a group by e.b",
        [
            "HashAggregate",
            "  Group Key: e.b",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-29): what
    # RP-1151 leaves -- under a WHERE constant the class fixes, a sorted
    # GroupAggregate over the Nested Loop RP-1065 draws.
    "a group by over a join a constant fixes is a sorted group aggregate": (
        "RP-1151",
        _ANALYSED,
        "explain (costs off) select count(*) from e join k on e.a = k.a where e.a = 3 group by e.b",
        [
            "GroupAggregate",
            "  Group Key: e.b",
            "  ->  Sort",
            "        Sort Key: e.b",
            "        ->  Nested Loop",
            "              ->  Seq Scan on e",
            "                    Filter: (a = 3)",
            "              ->  Index Only Scan using k_pkey on k",
            "                    Index Cond: (a = 3)",
        ],
    ),
    "explain verbose of an aggregate prints its output": (
        "RP-1152",
        _ANALYSED,
        "explain (verbose, costs off) select count(*) from e",
        [
            "Aggregate",
            "  Output: count(*)",
            "  ->  Seq Scan on public.e",
            "        Output: a, b",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1107, fixed): a
    # one-row constant subquery joined on a column is pulled up, its
    # constant the scan's Filter; and with no aggregate the scan is alone.
    "a join to a one-row subquery on a column is the scan's filter": (
        "RP-1107:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e join (select 3 as c) x on e.a = x.c",
        ["Seq Scan on e", "  Filter: (a = 3)"],
    ),
    "a cross join to a one-row subquery sorts by its qualified key": (
        "RP-1107:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e cross join (select 1) x order by e.b",
        ["Sort", "  Sort Key: e.b", "  ->  Seq Scan on e"],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1107): an aggregate over a comma join prints the join under its
    # key, as over an explicit JOIN.
    "a group by over a comma join prints the join": (
        "RP-1159",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e, k where e.a = k.a group by e.b",
        [
            "HashAggregate",
            "  Group Key: e.b",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1107): a group by over the one row a WHERE equality leaves sorts.
    "a group by over a one-row filter is a group aggregate": (
        "RP-1160",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e where e.a = 3 group by e.b",
        [
            "GroupAggregate",
            "  Group Key: b",
            "  ->  Sort",
            "        Sort Key: b",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1107): the one-row subqueries the pull-up leaves as written.
    "a one-row subquery under a star is pulled up": (
        "RP-1161",
        _ANALYSED,
        "explain (costs off) select * from e, (select 1 c) x",
        ["Seq Scan on e"],
    ),
    "a one-row subquery with a false where is a one-time filter": (
        "RP-1161",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e, (select 1 where false) x group by e.b",
        ["HashAggregate", "  Group Key: e.b", "  ->  Result", "        One-Time Filter: false"],
    ),
    "a volatile one-row subquery is a result under the nested loop": (
        "RP-1161",
        _ANALYSED,
        "explain (costs off) select e.b, count(*) from e, (select random() r) x group by e.b",
        [
            "HashAggregate",
            "  Group Key: e.b",
            "  ->  Nested Loop",
            "        ->  Result",
            "        ->  Seq Scan on e",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1105, fixed): a
    # comma chain's WHERE equalities join the class as an ON's do, and the
    # constant replaces them -- no join prints a Join Filter (once Hash
    # Joins with `Join Filter: (e.a = k.a)` and `(k2.a = e.a)`).
    "a three-way comma join's class constant is each inner index's cond": (
        "RP-1105:fixed",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e, k, k k2 "
        "where e.a = k.a and k2.a = e.a and e.a = 3",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise: the constant fixing a member other than the first
    # table's, the equalities chained through `k`.
    "a three-way comma join's class constant on its last member": (
        "RP-1105:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 "
        "where e.a = k.a and k2.a = k.a and k2.a = 5",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 5)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 5)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 5)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1105): a comma chain's conjunct over two tables that is not one of
    # the class's equalities stays the lowest join's Join Filter over the
    # same Nested Loops; Hash Joins printed every WHERE equality as a Join
    # Filter beside it (fixed, RP-1153).
    "a three-way comma join's class constant beside a join filter": (
        "RP-1153:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 "
        "where e.a = k.a and k2.a = e.a and e.a = 3 and e.b <> k.b",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (e.b <> k.b)",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise (RP-1153): a filter over the first and last tables is the
    # top join's, and only the tables it reads leave their index-only scan.
    "a three-way comma join's class constant beside a top join filter": (
        "RP-1153:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 "
        "where e.a = k.a and k2.a = e.a and e.a = 3 and e.b <> k2.b",
        [
            "Nested Loop",
            "  Join Filter: (e.b <> k2.b)",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise (RP-1153): each filter on the lowest join holding its tables.
    "a three-way comma join's class constant beside two join filters": (
        "RP-1153:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 "
        "where e.a = k.a and k2.a = e.a and e.a = 3 and e.b <> k.b and k.b <> k2.b",
        [
            "Nested Loop",
            "  Join Filter: (k.b <> k2.b)",
            "  ->  Nested Loop",
            "        Join Filter: (e.b <> k.b)",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise (RP-1153): a `<` over two tables is a Join Filter alike.
    "a three-way comma join's class constant beside an inequality join filter": (
        "RP-1153:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 "
        "where e.a = k.a and k2.a = e.a and e.a = 3 and e.b < k.b",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (e.b < k.b)",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise (RP-1153): an ON chain's WHERE filter over two tables.
    "an on chain's class constant beside a where join filter": (
        "RP-1153:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a join k k2 on k2.a = e.a "
        "where e.a = 3 and e.b <> k2.b",
        [
            "Nested Loop",
            "  Join Filter: (e.b <> k2.b)",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (found while working RP-1153): an `=`
    # over two tables that is not a column pair is an equivalence class of
    # its own, here the lower join's Join Filter over the same Nested
    # Loops; Hash Joins over Seq Scans printed here.
    "a three-way comma join's class constant beside an expression equality": (
        "RP-1316:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 "
        "where e.a = k.a and k2.a = e.a and e.a = 3 and e.b = lower(k.b)",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (e.b = lower(k.b))",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # the class's clause names the outer member first, however it was written.
    "a three-way comma join's class constant beside a reversed equality": (
        "RP-1316:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and lower(k.b) = e.b",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (e.b = lower(k.b))",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # a member over both sides of the join goes before another.
    "a class constant chain's equality of a member over both sides": (
        "RP-1316:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and e.b = k.b || k2.b",
        [
            "Nested Loop",
            "  Join Filter: ((k.b || k2.b) = e.b)",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # a constant is the clause's second operand.
    "a class constant chain's equality with a constant": (
        "RP-1316:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and 6 = e.a + k.a",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: ((e.a + k.a) = 6)",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # the WHERE of a chain of ONs alike.
    "an explicit join chain's class constant beside an expression equality": (
        "RP-1316:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e join k on e.a = k.a join k k2 on k2.a = e.a where e.a = 3 and e.b = lower(k.b)",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (e.b = lower(k.b))",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # `order_qual_clauses` puts the cheaper conjunct first; they were in the WHERE's order.
    "a class constant chain's join filter is ordered by cost": (
        "RP-1650:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and lower(e.b) <> k.b and e.b <> k.b",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: ((e.b <> k.b) AND (lower(e.b) <> k.b))",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # a class's clause comes after the join's others, then the cost sorts them.
    "a class constant chain's equality goes after its other clauses": (
        "RP-1650:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and e.b = lower(k.b) and lower(e.b) <> k.b",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: ((lower(e.b) <> k.b) AND (e.b = lower(k.b)))",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # a second pair of columns is a class of its own; it made the chain Hash Joins.
    "a class constant chain beside another column equality": (
        "RP-1651:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and k2.b = e.b",
        [
            "Nested Loop",
            "  Join Filter: (e.b = k2.b)",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # an equality of two members the class already holds adds nothing; it made the chain Hash Joins.
    "a class constant chain whose class an equality repeats": (
        "RP-1651:fixed",
        _ANALYSED,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and k.a = k2.a and e.a = 3",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # over ten rows a side the Hash Join on the clause wins.
    "a class constant chain whose expression equality hashes": (
        "RP-1316",
        _REPEATED_KEYS,
        "explain (costs off) select d.b "
        "from d5 d, d5 d2, k where d.a = d2.a and k.a = d.a and d.a = 1 and d.b = lower(d2.b)",
        [
            "Nested Loop",
            "  ->  Hash Join",
            "        Hash Cond: (d.b = lower(d2.b))",
            "        ->  Seq Scan on d5 d",
            "              Filter: (a = 1)",
            "        ->  Hash",
            "              ->  Seq Scan on d5 d2",
            "                    Filter: (a = 1)",
            "  ->  Index Only Scan using k_pkey on k",
            "        Index Cond: (a = 1)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # over 500 rows it wins in another join order.
    "a class constant chain hashed below its first table": (
        "RP-1316",
        _REPEATED_KEYS,
        "explain (costs off) select d.b "
        "from d, k, k k2 where d.a = k.a and k2.a = d.a and d.a = 1 and d.b = lower(k.b)",
        [
            "Nested Loop",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 1)",
            "  ->  Hash Join",
            "        Hash Cond: (d.b = lower(k.b))",
            "        ->  Seq Scan on d",
            "              Filter: (a = 1)",
            "        ->  Hash",
            "              ->  Index Scan using k_pkey on k",
            "                    Index Cond: (a = 1)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # two equalities of one member are one class, which restricts `e`'s scan.
    "a class constant chain whose equalities share a member": (
        "RP-1316",
        _REPEATED_KEYS,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and lower(e.b) = k.b and upper(e.b) = k.b",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (lower(e.b) = k.b)",
            "        ->  Seq Scan on e",
            "              Filter: ((a = 3) AND (lower(b) = upper(b)))",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # a constant in the other class restricts each member's scan.
    "a class constant chain whose equality's member is fixed": (
        "RP-1316",
        _REPEATED_KEYS,
        "explain (costs off) select e.b "
        "from e, k, k k2 where e.a = k.a and k2.a = e.a and e.a = 3 "
        "and e.b = lower(k.b) and e.b = 'v3'",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: ((a = 3) AND (b = 'v3'::text))",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "              Filter: (lower(b) = 'v3'::text)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on PostgreSQL 15.20, a private cluster (RP-1316):
    # the ON's equality is the same clause.
    "a class constant chain with an expression equality in its on": (
        "RP-1316",
        _REPEATED_KEYS,
        "explain (costs off) select e.b "
        "from e join k on e.a = k.a and e.b = lower(k.b) join k k2 on k2.a = e.a where e.a = 3",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        Join Filter: (e.b = lower(k.b))",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured likewise: a FROM of an explicit JOIN and a comma item. The
    # WHERE printed nowhere -- no join clause for `k2.a = e.a`, no Filter
    # for `e.a = 3` (fixed, RP-1154).
    "a join beside a comma item hashes on the where's equality": (
        "RP-1154:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a, k k2 where k2.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    "a join beside a comma item takes the where's class constant": (
        "RP-1154:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a, k k2 "
        "where k2.a = e.a and e.a = 3",
        [
            "Nested Loop",
            "  ->  Nested Loop",
            "        ->  Seq Scan on e",
            "              Filter: (a = 3)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k k2",
            "        Index Cond: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1154): beside the
    # ON, a comma item's two-member class is its join's clause, and a
    # redundant equality of the class adds none.
    "a join beside a comma item hashes on a two-member class": (
        "RP-1154:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a, k k2 where k2.b = e.b",
        [
            "Hash Join",
            "  Hash Cond: (e.b = k2.b)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    "a join beside a comma item hashes once on a redundant equality": (
        "RP-1154:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a, k k2 "
        "where k2.a = e.a and k2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    # Measured likewise: a three-table comma join's WHERE equalities make
    # the class whose first members each join hashes on; they printed as
    # Join Filters of Hash Joins with no Hash Cond (fixed, RP-1321).
    "a three-way comma join hashes on its where's class": (
        "RP-1321:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 where e.a = k.a and k2.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    "a three-way comma join hashes on two classes": (
        "RP-1321:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 where e.a = k.a and k2.b = k.b",
        [
            "Hash Join",
            "  Hash Cond: (k.b = k2.b)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    "a three-way comma join's where order makes its class": (
        "RP-1321:fixed",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 where k2.a = e.a and e.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on k k2",
        ],
    ),
    # Measured likewise: a FROM with a comma item in PostgreSQL's join
    # search order; it was drawn in the FROM list's (RP-1322).
    "a join beside a filtered comma item is searched": (
        "RP-1322",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a, k k2 "
        "where k2.a = e.a and k2.b = 'v1'",
        [
            "Hash Join",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = k2.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k k2",
            "                          Filter: (b = 'v1'::text)",
        ],
    ),
    "a three-way comma join with a filtered table is searched": (
        "RP-1322",
        _ANALYSED,
        "explain (costs off) select e.b from e, k, k k2 "
        "where e.a = k.a and k2.a = e.a and k2.b = 'v1'",
        [
            "Hash Join",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = k2.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k k2",
            "                          Filter: (b = 'v1'::text)",
        ],
    ),
    "a comma item written first is searched": (
        "RP-1322",
        _ANALYSED,
        "explain (costs off) select e.b from k k2, e join k on e.a = k.a where k2.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k2.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k k2",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a join filter over a comma item is searched": (
        "RP-1322",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a, k k2 "
        "where k2.a = e.a and e.b <> k2.b",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k2.a)",
            "        Join Filter: (e.b <> k2.b)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k k2",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a comma item beside an on of another column is searched": (
        "RP-1322",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.b = k.b, k k2 where k2.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k2.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k k2",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a cross join's where equality is searched": (
        "RP-1322",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a cross join k k2 "
        "where k2.a = e.a and k2.b = 'v1'",
        [
            "Hash Join",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = k2.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k k2",
            "                          Filter: (b = 'v1'::text)",
        ],
    ),
    "a comma item joined to a later one is searched in range table order": (
        "RP-1322",
        _COMMA,
        "explain (costs off) select e.a, f.a, s.a from e, f, s where e.a = s.a and f.c = s.c",
        [
            "Hash Join",
            "  Hash Cond: (f.c = s.c)",
            "  ->  Seq Scan on f",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = s.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on s",
        ],
    ),
    "a comma class's filtered table is probed": (
        "RP-1322",
        _COMMA,
        "explain (costs off) select f.a, e.a, k.a from f, e, k "
        "where f.a = e.a and k.a = f.a and f.c = 5",
        [
            "Nested Loop",
            "  Join Filter: (f.a = k.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = f.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on f",
            "                    Filter: (c = 5)",
            "  ->  Index Only Scan using k_pkey on k",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "a three-way comma join lists its pair's filters first": (
        "RP-1322",
        _COMMA,
        "explain (costs off) select f.a, e.a, s.a from f, e, s "
        "where e.a = s.a and f.a = e.a and f.c <> s.c and f.b <> e.b",
        [
            "Hash Join",
            "  Hash Cond: (f.a = e.a)",
            "  Join Filter: ((f.b <> e.b) AND (f.c <> s.c))",
            "  ->  Seq Scan on f",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = s.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on s",
        ],
    ),
    "a three-way on chain lists its pair's filters first": (
        "RP-1322",
        _COMMA,
        "explain (costs off) select f.a, e.a, s.a from f join e on f.a = e.a join s on e.a = s.a "
        "where f.c <> s.c and f.b <> e.b",
        [
            "Hash Join",
            "  Hash Cond: (f.a = e.a)",
            "  Join Filter: ((f.b <> e.b) AND (f.c <> s.c))",
            "  ->  Seq Scan on f",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = s.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on s",
        ],
    ),
    "a chain's where filter is searched": (
        "RP-1322",
        _COMMA,
        "explain (costs off) select e.a, k.a, f.a from e join k on e.b = k.b join f on f.a = e.a "
        "where k.a <> f.c",
        [
            "Hash Join",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: (k.a <> f.c)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = f.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on f",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    # Measured likewise: shapes of a comma join the search still declines.
    "a comma item beside a left join is searched": (
        "RP-1671",
        _COMMA,
        "explain (costs off) select e.a, k.a, s.a from e left join k on e.a = k.a, s "
        "where s.a = e.a",
        [
            "Nested Loop Left Join",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = s.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on s",
            "  ->  Index Only Scan using k_pkey on k",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "a comma item beside a join using is searched": (
        "RP-1671",
        _COMMA,
        "explain (costs off) select e.b, f.b from e join k using (a), f where f.b = e.b",
        [
            "Nested Loop",
            "  ->  Hash Join",
            "        Hash Cond: (e.b = f.b)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on f",
            "  ->  Index Only Scan using k_pkey on k",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "a comma item beside an on filter is searched": (
        "RP-1671",
        _COMMA,
        "explain (costs off) select e.a, k.a, f.a from e join k on e.a = k.a and e.b <> k.b, f "
        "where f.a = e.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (e.b <> k.b)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = f.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on f",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a comma item joined on two columns is searched": (
        "RP-1671",
        _ANALYSED,
        "explain (costs off) select e.a, k.a, k2.a from e join k on e.a = k.a, k k2 "
        "where k2.a = e.a and k2.b = k.b",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: ((k.a = k2.a) AND (k.b = k2.b))",
            "              ->  Seq Scan on k",
            "              ->  Hash",
            "                    ->  Seq Scan on k k2",
        ],
    ),
    "a comma item no clause joins is materialized": (
        "RP-1671",
        _COMMA,
        "explain (costs off) select e.a, s.a, f.a from e, s, f "
        "where e.a = s.a and f.a < 3 and s.c = 1",
        [
            "Nested Loop",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = s.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on s",
            "                    Filter: (c = 1)",
            "  ->  Materialize",
            "        ->  Seq Scan on f",
            "              Filter: (a < 3)",
        ],
    ),
    "a three-way comma join with an or filter is searched": (
        "RP-1671",
        _COMMA,
        "explain (costs off) select f.a, e.a, s.a from f, e, s "
        "where e.a = s.a and f.a = e.a and (f.c <> s.c or f.c = 3)",
        [
            "Hash Join",
            "  Hash Cond: (f.a = e.a)",
            "  Join Filter: ((f.c <> s.c) OR (f.c = 3))",
            "  ->  Seq Scan on f",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = s.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on s",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): with a
    # second ON clause the expression's side is the probe side.
    # A hash join on an expression and a column pair was unpriced, and
    # hashed the expression's side (RP-1058).
    "a hash join on an expression and a column pair hashes the column side": (
        "RP-1058",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a + 1 and e.b = k.b",
        [
            "Hash Join  (cost=30.00..54.75 rows=100 width=3)",
            "  Hash Cond: (((k.a + 1) = e.a) AND (k.b = e.b))",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the clauses in the other order.
    "a hash join on a column pair and an expression keeps the on order": (
        "RP-1058",
        _ANALYSED,
        "explain select e.b from e join k on e.b = k.b and e.a = k.a + 1",
        [
            "Hash Join  (cost=30.00..54.75 rows=100 width=3)",
            "  Hash Cond: ((k.b = e.b) AND ((k.a + 1) = e.a))",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the expression on the left table's
    # side, which stays the probe side.
    "a hash join on an expression of the left table and a column pair": (
        "RP-1058",
        _ANALYSED,
        "explain select * from e join k on e.a + 1 = k.a and e.b = k.b",
        [
            "Hash Join  (cost=30.00..50.38 rows=100 width=14)",
            "  Hash Cond: (((e.a + 1) = k.a) AND (e.b = k.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19: two expression keys and no column
    # pair, each a hash clause charging its own operators.
    "a hash join on two expression keys": (
        "RP-1058",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a + 1 and e.b = k.b || 'x'",
        [
            "Hash Join  (cost=30.00..55.05 rows=5 width=3)",
            "  Hash Cond: (((k.a + 1) = e.a) AND ((k.b || 'x'::text) = e.b))",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-1058): `e.a`,
    # `(k.a - 1)` and `k.a` are one equivalence class, which hashes on
    # its column members and filters `k` by the rest. It was an unpriced
    # Hash Join on both clauses (RP-1117).
    "an expression key sharing a column with a column pair joins its class": (
        "RP-1117",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a - 1 and e.a = k.a",
        [
            "Hash Join  (cost=20.06..37.70 rows=5 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=4)",
            "              Filter: ((a - 1) = a)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (RP-1117): the clauses in the other
    # order add `k.a` to the class first, so the restriction reads it
    # first.
    "an expression key after its column pair restricts in class order": (
        "RP-1117",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a and e.a = k.a - 1",
        [
            "Hash Join  (cost=20.06..37.70 rows=5 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=4)",
            "              Filter: (a = (a - 1))",
        ],
    ),
    # Measured on PostgreSQL 15.20 (RP-1117): no column pair, so the join
    # clause is the first expression member, scoring one plain column; it
    # was an unpriced Nested Loop on both clauses.
    "two expression keys sharing a column hash on the first": (
        "RP-1117",
        _ANALYSED,
        "explain select e.b from e join e e2 on e.a = e2.a + 1 and e.a = e2.a * 2",
        [
            "Hash Join  (cost=22.56..42.61 rows=5 width=3)",
            "  Hash Cond: (e.a = (e2.a + 1))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=22.50..22.50 rows=5 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..22.50 rows=5 width=4)",
            "              Filter: ((a + 1) = (a * 2))",
        ],
    ),
    # Measured on PostgreSQL 15.20 (RP-1117): the restricted `e` is the
    # hashed side.
    "an expression class restricting the left table hashes it": (
        "RP-1117",
        _ANALYSED,
        "explain select e.b from e join k on e.a - 1 = k.a and e.a = k.a",
        [
            "Hash Join  (cost=20.06..38.86 rows=5 width=3)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=5 width=7)",
            "              Filter: ((a - 1) = a)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (RP-1117): four members, two
    # restrictions of `k`, cheapest first (`order_qual_clauses`).
    "an expression class of four members orders its restrictions by cost": (
        "RP-1117",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a + 1 and e.a = k.a * 2 and e.a = k.a",
        [
            "Hash Join  (cost=27.51..45.15 rows=1 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=27.50..27.50 rows=1 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..27.50 rows=1 width=4)",
            "              Filter: (((a * 2) = a) AND ((a + 1) = (a * 2)))",
        ],
    ),
    # Measured on PostgreSQL 15.20 (RP-1117): a text class.
    "a text expression key sharing a column joins its class": (
        "RP-1117",
        _ANALYSED,
        "explain select e.b from e join k on e.b = k.b || 'x' and e.b = k.b",
        [
            "Hash Join  (cost=20.06..48.81 rows=500 width=3)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=3)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=3)",
            "              Filter: ((b || 'x'::text) = b)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (RP-1117): VERBOSE prefixes the
    # restriction, and the join clause makes `k` inner unique.
    "an expression class under verbose": (
        "RP-1117",
        _ANALYSED,
        "explain verbose select e.b from e join k on e.a = k.a - 1 and e.a = k.a",
        [
            "Hash Join  (cost=20.06..37.70 rows=5 width=3)",
            "  Output: e.b",
            "  Inner Unique: true",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=4)",
            "        Output: k.a",
            "        ->  Seq Scan on public.k  (cost=0.00..20.00 rows=5 width=4)",
            "              Output: k.a",
            "              Filter: ((k.a - 1) = k.a)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (found while working RP-1117): the
    # WHERE's conjunct and the class's restriction filtered `k` together
    # (RP-1171).
    "an expression class beside a where restricts its side by both": (
        "RP-1171",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a - 1 and e.a = k.a where k.b = 'v1'",
        [
            "Hash Join  (cost=22.51..40.15 rows=1 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=22.50..22.50 rows=1 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..22.50 rows=1 width=4)",
            "              Filter: ((b = 'v1'::text) AND ((a - 1) = a))",
        ],
    ),
    # Measured on PostgreSQL 15.20 (found while working RP-1117).
    "an expression class beside an on inequality keeps it the join filter": (
        "RP-1171",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a - 1 and e.a = k.a and e.b < k.b",
        [
            "Hash Join  (cost=20.06..37.69 rows=2 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (e.b < k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=7)",
            "              Filter: ((a - 1) = a)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (found while working RP-1117).
    "an aggregate over an expression class prices its join": (
        "RP-1171",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a - 1 and e.a = k.a",
        [
            "Aggregate  (cost=37.71..37.72 rows=1 width=8)",
            "  ->  Hash Join  (cost=20.06..37.70 rows=5 width=0)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Hash  (cost=20.00..20.00 rows=5 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=4)",
            "                    Filter: ((a - 1) = a)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (found while working RP-1117): a comma
    # join's WHERE makes the same class as an ON.
    "a comma join's expression equality joins its class": (
        "RP-1171",
        _ANALYSED,
        "explain select e.b from e, k where e.a = k.a - 1 and e.a = k.a",
        [
            "Hash Join  (cost=20.06..37.70 rows=5 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=4)",
            "              Filter: ((a - 1) = a)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (found while working RP-1117): both
    # sides restricted to 5 rows, a Materialize loop was cheapest; the
    # nested loop, added before the hash paths, is kept (RP-1171).
    "an expression class restricting both sides nests loops": (
        "RP-1171",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a + 1 and e.a - 1 = k.a and e.a = k.a",
        [
            "Nested Loop  (cost=0.00..40.39 rows=1 width=3)",
            "  Join Filter: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=5 width=7)",
            "        Filter: (a = (a - 1))",
            "  ->  Materialize  (cost=0.00..20.02 rows=5 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=4)",
            "              Filter: ((a + 1) = a)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1171): a join
    # filter written before the class's equalities makes no member.
    "an expression class beside an on inequality written first": (
        "RP-1171",
        _ANALYSED,
        "explain select e.b from e join k on e.b < k.b and e.a = k.a - 1 and e.a = k.a",
        [
            "Hash Join  (cost=20.06..37.69 rows=2 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (e.b < k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=7)",
            "              Filter: ((a - 1) = a)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1171): a WHERE, a
    # join filter and the class's restriction together.
    "an expression class beside a where and an on inequality": (
        "RP-1171",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a - 1 and e.a = k.a and k.b > e.b"
        " where k.b > 'v1'",
        [
            "Hash Join  (cost=22.55..40.17 rows=1 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (k.b > e.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=22.50..22.50 rows=4 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..22.50 rows=4 width=7)",
            "              Filter: ((b > 'v1'::text) AND ((a - 1) = a))",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1171): a plain aggregate over the nested loop.
    "an aggregate over an expression class restricting both sides nests loops": (
        "RP-1171",
        _ANALYSED,
        "explain select count(*) from e join k on e.a = k.a + 1 and e.a - 1 = k.a and e.a = k.a",
        [
            "Aggregate  (cost=40.39..40.40 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.00..40.39 rows=1 width=0)",
            "        Join Filter: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=5 width=4)",
            "              Filter: (a = (a - 1))",
            "        ->  Materialize  (cost=0.00..20.02 rows=5 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..20.00 rows=5 width=4)",
            "                    Filter: ((a + 1) = a)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1171): the join filter's `k.b` is in `k`'s width beside the WHERE
    # that also reads it.
    "a join filter's column beside a where is carried by its scan": (
        "RP-1346",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a and k.b > e.b where k.b > 'v1'",
        [
            "Hash Join  (cost=27.50..45.12 rows=267 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (k.b > e.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=800 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=800 width=7)",
            "              Filter: (b > 'v1'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1171): the WHERE's constant joins the class, which then needs no
    # join clause.
    "an expression class beside a where fixing its column takes the constant": (
        "RP-1347",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a - 1 and e.a = k.a where k.a = 3",
        [
            "Nested Loop  (cost=0.28..25.81 rows=1 width=3)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=4)",
            "        Index Cond: (a = 3)",
            "        Filter: ((a - 1) = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1171): the IN list costs more than the class's restriction, which
    # `order_qual_clauses` puts first.
    "an expression class beside a where in list orders the list last": (
        "RP-1347",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a - 1 and e.a = k.a"
        " where k.b in ('v1', 'v2', 'v3', 'v4', 'v5')",
        [
            "Hash Join  (cost=26.29..43.92 rows=3 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=26.25..26.25 rows=3 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..26.25 rows=3 width=4)",
            "              Filter: (((a - 1) = a) AND (b = ANY ('{v1,v2,v3,v4,v5}'::text[])))",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1171): a hash join on the expression, the inequality its filter.
    "a join on an expression key beside an inequality is a hash join": (
        "RP-1240",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a - 1 and k.b > e.b",
        [
            "Hash Join  (cost=27.50..60.00 rows=333 width=3)",
            "  Hash Cond: ((k.a - 1) = e.a)",
            "  Join Filter: (k.b > e.b)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966).
    "an order by over a join prints its sort": (
        "RP-1056",
        _ANALYSED,
        "explain (costs off) select e.b, k.b from e join k on e.a = k.a order by k.a",
        [
            "Sort",
            "  Sort Key: k.a",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
        ],
    ),
    # Measured on PostgreSQL 15.20 (RP-1056): `cost_sort` over the join's
    # cheapest path, the ORDER BY column no path yields in order.
    "an order by over a join prices its sort": (
        "RP-1056",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a order by e.b",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: e.b",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by a column the select list does not take sorts the join": (
        "RP-1056",
        _ANALYSED,
        "explain select k.b from e join k on e.a = k.a order by e.b",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: e.b",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by descending over a left join prices its sort": (
        "RP-1056",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a order by k.b desc",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: k.b DESC",
            "  ->  Hash Left Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by over a filtered join prices its sort": (
        "RP-1056",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.b = 'v1' order by k.b",
        [
            "Sort  (cost=41.82..42.07 rows=100 width=6)",
            "  Sort Key: k.b",
            "  ->  Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "        Hash Cond: (k.a = e.a)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "              ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "                    Filter: (b = 'v1'::text)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (found while working RP-1056).
    "an order by a join key over a join prices its sort": (
        "RP-1119",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a order by k.a",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=10)",
            "  Sort Key: k.a",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=10)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by an output alias over a join prices its sort": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select e.b as x, k.b from e join k on e.a = k.a order by x",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: e.b",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by over a join a where fixes prices its sort": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where k.a = 5 order by e.b",
        [
            "Sort  (cost=25.81..25.82 rows=1 width=6)",
            "  Sort Key: e.b",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 5)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 5)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1119): an ORDER BY
    # kept above joined rows -- an ordinal, a comma join, a column the
    # select list does not take, a LEFT join's nullable side, a filtered
    # side -- and over a Nested Loop a WHERE constant leaves, each
    # `cost_sort` over the join's cheapest path.
    "an order by an ordinal over a join prices its sort": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a order by 1",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: e.b",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by over a comma join prices its sort": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select k.b from e, k where e.a = k.a order by e.b desc",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: e.b DESC",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by the nullable side over joined rows prices its sort": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select e.b as x from e left join k on e.a = k.a order by k.b",
        [
            "Sort  (cost=94.97..97.47 rows=1000 width=6)",
            "  Sort Key: k.b",
            "  ->  Hash Left Join  (cost=27.50..45.14 rows=1000 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by over filtered joined rows prices its sort": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select e.b as x, k.b from e join k on e.a = k.a where e.b > 'v1' order by k.b",
        [
            "Sort  (cost=85.69..87.69 rows=800 width=6)",
            "  Sort Key: k.b",
            "  ->  Hash Join  (cost=27.50..47.11 rows=800 width=6)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=800 width=7)",
            "              Filter: (b > 'v1'::text)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an order by over a comma join a where fixes prices its sort": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select e.b, k.b from e, k where e.a = k.a and k.a = 5 order by e.b",
        [
            "Sort  (cost=25.81..25.82 rows=1 width=6)",
            "  Sort Key: e.b",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 5)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 5)",
        ],
    ),
    "an order by a column not selected over a join a where fixes": (
        "RP-1119:fixed",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a where k.a = 5 order by k.b desc",
        [
            "Sort  (cost=25.81..25.82 rows=1 width=6)",
            "  Sort Key: k.b DESC",
            "  ->  Nested Loop  (cost=0.28..25.80 rows=1 width=6)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 5)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 5)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1119): a WHERE constant in the ORDER BY column's equivalence class
    # makes its pathkey redundant (`pathkey_is_redundant`), so no Sort.
    "an order by a column a where fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.b = 'v1' order by e.b",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "an order by an alias a where fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b as x, k.b from e join k on e.a = k.a where e.b = 'v1' order by x",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "an order by a join key a where fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where k.a = 5 order by k.a",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=10)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 5)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1172): a key the
    # WHERE fixes, in any direction, through an inner join's clause or a
    # cross-type constant of its operator family, is no Sort either.
    "an order by a column the where fixes through the join key sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where k.a = 5 order by e.a",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=10)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 5)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
        ],
    ),
    "an order by a column a comma join's where fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b, k.b from e, k where e.a = k.a and e.b = 'v1' order by e.b",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a descending order by a column a where fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.b = 'v1' order by e.b desc",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "an order by a fixed column nulls first sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain"
        " select e.b, k.b from e join k on e.a = k.a where e.b = 'v1' order by e.b nulls first",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "an order by a left join's preserved column a where fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b, k.b from e left join k on e.a = k.a where e.b = 'v1' order by e.b",
        [
            "Hash Right Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "an order by an ordinal a where fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.b = 'v1' order by 1",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "an order by a column a cross-type where constant fixes sorts nothing": (
        "RP-1172",
        _ANALYSED,
        "explain select e.b as x, k.b from e, k where e.a = k.a and e.a = 5::bigint order by e.a",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=10)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = '5'::bigint)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = '5'::bigint)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1172): a key a WHERE constant fixes over one table, or beside
    # another key, is no Sort and no Sort Key either; and the counts below
    # a join whose WHERE filters one side.
    "a single table's order by a column a where fixes sorts nothing": (
        "RP-1348",
        _ANALYSED,
        "explain select e.b from e where e.b = 'v1' order by e.b",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=100 width=3)",
            "  Filter: (b = 'v1'::text)",
        ],
    ),
    "an index scan's order by the key a where fixes sorts nothing": (
        "RP-1348",
        _ANALYSED,
        "explain select * from k where a = 5 order by a",
        [
            "Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "  Index Cond: (a = 5)",
        ],
    ),
    "a join's sort keys only the order by columns no where fixes": (
        "RP-1348",
        _ANALYSED,
        "explain select e.b, k.b from e join k on e.a = k.a where e.b = 'v1' order by e.b, k.b",
        [
            "Sort  (cost=41.82..42.07 rows=100 width=6)",
            "  Sort Key: k.b",
            "  ->  Hash Join  (cost=18.75..38.50 rows=100 width=6)",
            "        Hash Cond: (k.a = e.a)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "              ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "                    Filter: (b = 'v1'::text)",
        ],
    ),
    "a single table's sort keys only the order by columns no where fixes": (
        "RP-1348",
        _ANALYSED,
        "explain select a from e where b = 'v1' and a > 5 order by b, a",
        [
            "Sort  (cost=23.32..23.57 rows=100 width=7)",
            "  Sort Key: a",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=100 width=7)",
            "        Filter: ((a > 5) AND (b = 'v1'::text))",
        ],
    ),
    "analyze of a join whose where filters one side counts its scans": (
        "RP-1349",
        _ANALYSED,
        "explain (analyze, timing off, summary off, costs off)"
        " select e.b, k.b from e join k on e.a = k.a where k.b = 'v1'",
        [
            "Hash Join (actual rows=100 loops=1)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=100 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 12kB",
            "        ->  Seq Scan on k (actual rows=100 loops=1)",
            "              Filter: (b = 'v1'::text)",
            "              Rows Removed by Filter: 900",
        ],
    ),
    "analyze of a join over an alias whose where filters one side counts its scans": (
        "RP-1349",
        _ANALYSED,
        "explain (analyze, timing off, summary off, costs off)"
        " select e.b as x, k.b from e join k on e.a = k.a where e.b = 'v1'",
        [
            "Hash Join (actual rows=100 loops=1)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=100 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 12kB",
            "        ->  Seq Scan on e (actual rows=100 loops=1)",
            "              Filter: (b = 'v1'::text)",
            "              Rows Removed by Filter: 900",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1119): the Hash of a comma join's inner side, which stored `k`'s
    # columns in the table's order, `(a, b)`, a byte shorter than the
    # target list's `(b, a)`, and printed 47kB (fixed, RP-1173).
    "analyze of a comma join counts its hash table's memory": (
        "RP-1173",
        _ANALYSED,
        "explain (analyze, timing off, summary off, costs off)"
        " select e.b, k.b from e, k where e.a = k.a",
        [
            "Hash Join (actual rows=1000 loops=1)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 48kB",
            "        ->  Seq Scan on k (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966).
    "a three-way hash join names the class's first member": (
        "RP-1057",
        _ANALYSED,
        "explain (costs off) select k.b, e2.b from e join k on e.a = k.a join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (2026-11-25): the
    # class's members are in the order `process_equivalence` adds them,
    # each ON's two columns as written, so `k.a = e.a` puts `k.a` first.
    "a chain's class written right key first names that key": (
        "RP-1057",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on k.a = e.a join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Hash Cond: (k.a = e2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    "a chain's class whose first member is the second table's": (
        "RP-1057",
        _ANALYSED,
        "explain (costs off) select e.b from e join e e2 on e2.a = e.a join k on k.a = e2.a",
        [
            "Hash Join",
            "  Hash Cond: (e2.a = k.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = e2.a)",
            "        ->  Seq Scan on e",
            "        ->  Hash",
            "              ->  Seq Scan on e e2",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "a four-way chain over one class joins each on its first member": (
        "RP-1057",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a join e e2 on e2.a = k.a "
        "join e e3 on e3.a = e2.a",
        [
            "Hash Join",
            "  Hash Cond: (e.a = e3.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = e2.a)",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
            "        ->  Hash",
            "              ->  Seq Scan on e e2",
            "  ->  Hash",
            "        ->  Seq Scan on e e3",
        ],
    ),
    "a chain's class under an order by": (
        "RP-1057",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a join e e2 on e2.a = k.a "
        "order by e.b",
        [
            "Sort",
            "  Sort Key: e.b",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = e2.a)",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = k.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on k",
            "        ->  Hash",
            "              ->  Seq Scan on e e2",
        ],
    ),
    "a chain's class beside a filter on a column outside it": (
        "RP-1057",
        _ANALYSED,
        "explain (costs off) select e.b from e join k on e.a = k.a join e e2 on e2.a = k.a "
        "where e.b <> 'x'",
        [
            "Hash Join",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Join",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e",
            "              Filter: (b <> 'x'::text)",
            "        ->  Hash",
            "              ->  Seq Scan on k",
            "  ->  Hash",
            "        ->  Seq Scan on e e2",
        ],
    ),
    "explain verbose of a chain over one class": (
        "RP-1057",
        _ANALYSED,
        "explain (verbose, costs off) select e.b, k.b from e join k on e.a = k.a "
        "join e e2 on e2.a = k.a",
        [
            "Hash Join",
            "  Output: e.b, k.b",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Hash Join",
            "        Output: e.b, e.a, k.b, k.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.b, k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.b, k.a",
            "  ->  Hash",
            "        Output: e2.a",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.a",
        ],
    ),
    "explain verbose of an inner index scan filtering an expression of both": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select k.b, e.a from e join k on e.a < k.a where e.a + k.a < 7",
        [
            "Nested Loop  (cost=0.28..8932.50 rows=111111 width=7)",
            "  Output: k.b, e.a",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=4)",
            "        Output: e.a, e.b",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..7.81 rows=111 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a > e.a)",
            "        Filter: ((e.a + k.a) < 7)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966): a hash
    # join whose WHERE compares an expression of the inner relation with
    # the outer's column is priced like any other. Priced since RP-1039.
    "a hash join with an expression join filter is priced": (
        "RP-1039",
        _ANALYSED,
        "explain select e.b from e join k on e.a = k.a where length(k.b) <> e.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=999 width=3)",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (length(k.b) <> e.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-966).
    # Measured on PostgreSQL 15.19 (found while working RP-1038; fixed,
    # RP-1068): the one-row index side is the loop's outer, its own cheapest
    # path, as no `<>` parameterizes it.
    "a nested loop over an inner relation's index qual is priced": (
        "RP-1068",
        _ANALYSED,
        "explain select e.b from e join k on e.a <> k.a where k.a = 5",
        [
            "Nested Loop  (cost=0.28..35.79 rows=999 width=3)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 5)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1068; fixed, RP-1124): the `<` reads the indexed side, which may be
    # parameterized, and its own equality's one-row path still wins as the
    # outer.
    "a nested loop over an index qual a join inequality also reads is priced": (
        "RP-1124",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a where k.a = 5",
        [
            "Nested Loop  (cost=0.28..35.79 rows=333 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 5)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1068; fixed, RP-1124): the other side's index scan parameterized by the one row.
    "a nested loop's one-row outer parameterizes the other index": (
        "RP-1124",
        _ANALYSED,
        "explain select x.b from k x join k y on x.a < y.a where y.a = 5",
        [
            "Nested Loop  (cost=0.55..30.72 rows=333 width=3)",
            "  ->  Index Only Scan using k_pkey on k y  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 5)",
            "  ->  Index Scan using k_pkey on k x  (cost=0.28..19.10 rows=333 width=7)",
            "        Index Cond: (a < y.a)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1124): an indexed
    # side's own range path, materialised as the inner.
    "a nested loop materialises an indexed side's own range path": (
        "RP-1124",
        _ANALYSED,
        "explain select k.b from e join k on e.a < k.a where k.a > 990",
        [
            "Nested Loop  (cost=0.28..173.48 rows=3333 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Materialize  (cost=0.28..8.50 rows=10 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.45 rows=10 width=7)",
            "              Index Cond: (a > 990)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1124): an equality
    # and a bound of one column, both the one-row path's Index Cond.
    "a nested loop over an index equality and bound a join inequality reads": (
        "RP-1124",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a where k.a = 5 and k.a > 2",
        [
            "Nested Loop  (cost=0.28..35.80 rows=333 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: ((a > 2) AND (a = 5))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1124): the side's
    # own equality joins the parameterized scan's Index Cond, which wins
    # under a Memoize over the thirty-row outer of three values.
    "a parameterized index scan takes the side's own equality": (
        "RP-1124",
        _FEW_OUTER_VALUES,
        "explain select k.a from w join k on w.a < k.a where k.a = 5",
        [
            "Nested Loop  (cost=0.29..8.40 rows=10 width=4)",
            "  ->  Seq Scan on w  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Memoize  (cost=0.29..1.64 rows=1 width=4)",
            "        Cache Key: w.a",
            "        Cache Mode: binary",
            "        ->  Index Only Scan using k_pkey on k  (cost=0.28..1.63 rows=1 width=4)",
            "              Index Cond: ((a > w.a) AND (a = 5))",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1124): the same
    # over a B-tree that is not unique, a third of its rows equal.
    "a parameterized scan of a non-unique index takes the side's own equality": (
        "RP-1124",
        _FEW_OUTER_VALUES,
        "explain select d.b from w join d on w.a < d.a where d.a = 1",
        [
            "Nested Loop  (cost=0.29..162.66 rows=10000 width=3)",
            "  ->  Seq Scan on w  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Memoize  (cost=0.29..9.48 rows=333 width=7)",
            "        Cache Key: w.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using d_a on d  (cost=0.28..9.47 rows=333 width=7)",
            "              Index Cond: ((a > w.a) AND (a = 1))",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1124; fixed, RP-1244): the `=` the one-row path's Index Cond, the
    # `<>` its Filter. It printed zero costs.
    "a nested loop over an index equality beside another column's not-equal is priced": (
        "RP-1244",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a where k.a = 5 and k.b <> 'x'",
        [
            "Nested Loop  (cost=0.28..35.80 rows=333 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 5)",
            "        Filter: (b <> 'x'::text)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1244): the bound alone is
    # the index's selectivity, the `<>` a filter.
    "a nested loop materialises an index range beside another column's not-equal": (
        "RP-1244",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a where k.a > 990 and k.b <> 'v1'",
        [
            "Nested Loop  (cost=0.28..158.50 rows=3000 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.28..8.52 rows=9 width=4)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.47 rows=9 width=4)",
            "              Index Cond: (a > 990)",
            "              Filter: (b <> 'v1'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1244): the `=` joins the
    # parameterized scan's Index Cond, and the `<>` takes none of the
    # tuples it reads.
    "a parameterized index scan filters by the side's other column": (
        "RP-1244",
        _FEW_OUTER_VALUES,
        "explain select d.b from w join d on w.a < d.a where d.a = 1 and d.b <> 'v1'",
        [
            "Nested Loop  (cost=0.29..153.62 rows=9000 width=3)",
            "  ->  Seq Scan on w  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Memoize  (cost=0.29..10.32 rows=300 width=7)",
            "        Cache Key: w.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using d_a on d  (cost=0.28..10.31 rows=300 width=7)",
            "              Index Cond: ((a > w.a) AND (a = 1))",
            "              Filter: (b <> 'v1'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1244): an `=` of a column
    # no index holds is a filter too.
    "a parameterized index scan filters by an equality of no index": (
        "RP-1244",
        _FEW_OUTER_VALUES,
        "explain select d.b from w join d on w.a < d.a where d.a = 1 and d.b = 'v1'",
        [
            "Nested Loop  (cost=0.29..54.16 rows=1000 width=3)",
            "  ->  Seq Scan on w  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Memoize  (cost=0.29..10.32 rows=33 width=7)",
            "        Cache Key: w.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using d_a on d  (cost=0.28..10.31 rows=33 width=7)",
            "              Index Cond: ((a > w.a) AND (a = 1))",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1244): an `OR` reading no
    # indexed column is a filter.
    "a nested loop over an index equality beside an or of another column": (
        "RP-1244",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a"
        " where k.a = 5 and (k.b = 'v1' or k.b = 'v5')",
        [
            "Nested Loop  (cost=0.28..35.80 rows=333 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=4)",
            "        Index Cond: (a = 5)",
            "        Filter: ((b = 'v1'::text) OR (b = 'v5'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1244): a LEFT join's
    # nullable side.
    "a left nested loop over an index equality beside a not-equal": (
        "RP-1244",
        _FEW_OUTER_VALUES,
        "explain select w.a, k.b from w left join k on w.a < k.a and k.a = 5 and k.b <> 'x'",
        [
            "Nested Loop Left Join  (cost=0.29..8.41 rows=30 width=7)",
            "  ->  Seq Scan on w  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Memoize  (cost=0.29..1.64 rows=1 width=7)",
            "        Cache Key: w.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..1.63 rows=1 width=7)",
            "              Index Cond: ((a > w.a) AND (a = 5))",
            "              Filter: (b <> 'x'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1244; fixed, RP-1446): it printed `Filter: (x = 5)` and no Index
    # Cond.
    "a nested loop's bitmap scan prints its recheck and index conditions": (
        "RP-1446",
        _COMPOSITE_BESIDE,
        "explain select e.b from e join c2 on e.a < c2.x where c2.x = 5",
        [
            "Nested Loop  (cost=4.59..631.19 rows=13333 width=3)",
            "  Join Filter: (e.a < c2.x)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=4.59..16.29 rows=40 width=4)",
            "        ->  Bitmap Heap Scan on c2  (cost=4.59..16.09 rows=40 width=4)",
            "              Recheck Cond: (x = 5)",
            "              ->  Bitmap Index Scan on c2_xy  (cost=0.00..4.58 rows=40 width=0)",
            "                    Index Cond: (x = 5)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1244; fixed, RP-1447): the loop totals 8.415, which summed without
    # fused multiply-adds printed 8.41.
    "a memoized scan's rescan is summed as postgres sums it": (
        "RP-1447",
        _FEW_OUTER_VALUES,
        "explain select k.b from w join k on w.a < k.a where k.a = 5 and k.b <> 'x' and k.b <> 'y'",
        [
            "Nested Loop  (cost=0.29..8.42 rows=10 width=3)",
            "  ->  Seq Scan on w  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Memoize  (cost=0.29..1.64 rows=1 width=7)",
            "        Cache Key: w.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..1.63 rows=1 width=7)",
            "              Index Cond: ((a > w.a) AND (a = 5))",
            "              Filter: ((b <> 'x'::text) AND (b <> 'y'::text))",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1244): `a = 5` implies `a <> 7`.
    "a filter the index condition implies is not printed": (
        "RP-1443",
        _ANALYSED,
        "explain select a from k where a = 5 and a <> 7",
        [
            "Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (a = 5)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1244): the same in a nested loop's outer.
    "a nested loop side's filter its index condition implies is not printed": (
        "RP-1443",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a where k.a = 5 and k.a <> 7",
        [
            "Nested Loop  (cost=0.28..35.80 rows=333 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = 5)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1244): the join bounds `y`, a constant holds `x`.
    "a nested loop bounding a later index column is priced": (
        "RP-1444",
        _COMPOSITE_BESIDE,
        "explain select e.b from e join c2 on e.a < c2.y where c2.x = 5",
        [
            "Nested Loop  (cost=4.59..631.19 rows=13333 width=3)",
            "  Join Filter: (e.a < c2.y)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=4.59..16.29 rows=40 width=4)",
            "        ->  Bitmap Heap Scan on c2  (cost=4.59..16.09 rows=40 width=4)",
            "              Recheck Cond: (x = 5)",
            "              ->  Bitmap Index Scan on c2_xy  (cost=0.00..4.58 rows=40 width=0)",
            "                    Index Cond: (x = 5)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1244): an `OR` with an arm no index serves is a filter.
    "a nested loop over an index equality beside an or of its column is priced": (
        "RP-1445",
        _ANALYSED,
        "explain select e.b from e join k on e.a < k.a where k.a = 5 and (k.a = 7 or k.b = 'v5')",
        [
            "Nested Loop  (cost=0.28..35.80 rows=333 width=3)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.30 rows=1 width=4)",
            "        Index Cond: (a = 5)",
            "        Filter: ((a = 7) OR (b = 'v5'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1124): the WHERE's equality between the sides hashed. It was an
    # unpriced Nested Loop until RP-1240 hashed on an expression key beside
    # a join filter.
    "a where equality to a cast beside a join inequality is a hash join": (
        "RP-1245",
        _ANALYSED,
        "explain select k.b from e join k on e.a < k.a where k.a = e.b::int",
        [
            "Hash Join  (cost=27.50..45.38 rows=333 width=3)",
            "  Hash Cond: ((e.b)::integer = k.a)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1125, fixed; found
    # while working RP-1068): `cost_agg`'s AGG_PLAIN over the loop's rows.
    # The Aggregate and the loop were printed with zero costs until RP-1125.
    "an aggregate over a nested loop is priced": (
        "RP-1125",
        _ANALYSED,
        "explain select count(*) from e join k on e.a <> k.a",
        [
            "Aggregate  (cost=17530.00..17530.01 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=999000 width=0)",
            "        Join Filter: (e.a <> k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1125): the loop as
    # wide as the columns the aggregate reads, the outer scan as wide as
    # those and its join key.
    "an aggregate of a column over a nested loop is priced": (
        "RP-1125",
        _ANALYSED,
        "explain select count(e.b) from e join k on e.a <> k.a",
        [
            "Aggregate  (cost=17530.00..17530.01 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=999000 width=3)",
            "        Join Filter: (e.a <> k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1125).
    "an aggregate over a nested loop left join is priced": (
        "RP-1125",
        _ANALYSED,
        "explain select count(*) from e left join k on e.a <> k.a",
        [
            "Aggregate  (cost=17530.00..17530.01 rows=1 width=8)",
            "  ->  Nested Loop Left Join  (cost=0.00..15032.50 rows=999000 width=0)",
            "        Join Filter: (e.a <> k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1125): a cross
    # join reads no column of either side.
    "an aggregate over a cross join is priced": (
        "RP-1125",
        _ANALYSED,
        "explain select count(*) from e, k",
        [
            "Aggregate  (cost=15032.50..15032.51 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.00..12532.50 rows=1000000 width=0)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=0)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=0)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=0)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1125): the WHERE
    # the inner scan's Filter, as for the select (RP-1038).
    "an aggregate over a nested loop over a filtered inner relation is priced": (
        "RP-1125",
        _ANALYSED,
        "explain select count(*) from e join k on e.a <> k.a where k.b = 'v1'",
        [
            "Aggregate  (cost=1782.50..1782.51 rows=1 width=8)",
            "  ->  Nested Loop  (cost=0.00..1532.75 rows=99900 width=0)",
            "        Join Filter: (e.a <> k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Materialize  (cost=0.00..18.00 rows=100 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=4)",
            "                    Filter: (b = 'v1'::text)",
        ],
    ),
    # Priced since RP-1038: no index covers the inner's conjunct.
    "a nested loop over a filtered inner relation is priced": (
        "RP-1038",
        _ANALYSED,
        "explain select e.b from e join k on e.a <> k.a where k.b = 'v1'",
        [
            "Nested Loop  (cost=0.00..1532.75 rows=99900 width=3)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..18.00 rows=100 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=4)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the key deparsed, not its slot's name.
    "a computed sort key through an alias prints its expression": (
        "RP-1035",
        _ANALYSED,
        "explain select a from k x order by x.a*2",
        [
            "Sort  (cost=67.33..69.83 rows=1000 width=8)",
            "  Sort Key: ((a * 2))",
            "  ->  Seq Scan on k x  (cost=0.00..17.50 rows=1000 width=8)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the shared entry is computed once.
    # Measured on PostgreSQL 15.19 (RP-1036, fixed): the select list's call
    # was the scan's, one `procost` a row, its text 32 bytes wide.
    "a sort under a select list calling a function is priced": (
        "RP-1036:fixed",
        _ANALYSED,
        "explain select upper(b) from e order by lower(b)",
        [
            "Sort  (cost=69.83..72.33 rows=1000 width=64)",
            "  Sort Key: (lower(b))",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1000 width=64)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-1066): the key is a resjunk column
    # of the scan, named as itself. Named so since RP-1066 (it printed the
    # computed entry's `?column?`).
    "an order by on a column only a computed entry reads names the column": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain (costs off) select a+1 from e order by a",
        [
            "Sort",
            "  Sort Key: a",
            "  ->  Seq Scan on e",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-1066): a key is the expression its
    # name resolves to, never a target's output name -- an alias of a
    # column is the column, an output name over an expression that
    # expression. Named so since RP-1066 (`x`, `__order0`, `upper`).
    "an order by through an output name prints the expression": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain (costs off) select a as x, a*2 as a, upper(b) from e order by x, a, b",
        [
            "Sort",
            "  Sort Key: a, ((a * 2)), b",
            "  ->  Seq Scan on e",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-1066): the primary key returns `a`
    # in order, so there is no Sort.
    "an order by on a primary key a computed entry reads is an index scan": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain select a+1 from k order by a",
        ["Index Only Scan using k_pkey on k  (cost=0.28..45.77 rows=1000 width=8)"],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1066): with no
    # WHERE the index whose order is the ORDER BY's is read whole
    # (`build_index_paths`' useful pathkeys), a plain Index Scan when the
    # list reads a column the index does not hold.
    "an order by on a primary key reading another column is an index scan": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain select b from k order by a",
        ["Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)"],
    ),
    # PostgreSQL 15.20: descending, the same index read backwards.
    "a descending order by on a primary key is a backward index scan": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain select a from k order by a desc",
        ["Index Only Scan Backward using k_pkey on k  (cost=0.28..43.27 rows=1000 width=4)"],
    ),
    # PostgreSQL 15.20: under a LIMIT and an OFFSET, the Limit over the
    # index scan (`adjust_limit_rows_costs`), cheaper than over the bounded
    # Sort.
    "a limited order by on a primary key is a limit over the index scan": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain select a+1 from k order by a desc limit 2 offset 1",
        [
            "Limit  (cost=0.32..0.41 rows=2 width=8)",
            "  ->  Index Only Scan Backward using k_pkey on k  "
            "(cost=0.28..45.77 rows=1000 width=8)",
        ],
    ),
    # PostgreSQL 15.20: an OFFSET alone is a Limit too.
    "an offset order by on a primary key is a limit over the index scan": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain select a from k order by a offset 10",
        [
            "Limit  (cost=0.71..43.27 rows=990 width=4)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=4)",
        ],
    ),
    # PostgreSQL 15.20: over an unindexed table an OFFSET's Sort is not
    # bounded.
    "an offset order by over a sequential scan is a limit over an unbounded sort": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain select * from e order by a offset 10",
        [
            "Limit  (cost=64.85..67.33 rows=990 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: a",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # PostgreSQL 15.20: under ANALYZE the index-only scan counts the heap
    # pages the visibility map does not mark (none, before a VACUUM).
    "analyze of an order by on a primary key counts the heap fetches": (
        "RP-1066:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select a from k order by a desc",
        [
            "Index Only Scan Backward using k_pkey on k (actual rows=1000 loops=1)",
            "  Heap Fetches: 1000",
        ],
    ),
    # PostgreSQL 15.20: with `enable_indexscan` off the Sort wins again.
    "an order by on a primary key with index scans off is a sort": (
        "RP-1066:fixed",
        _ANALYSED + ["set enable_indexscan = off"],
        "explain select a from k order by a",
        [
            "Sort  (cost=64.83..67.33 rows=1000 width=4)",
            "  Sort Key: a",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # PostgreSQL 15.20: under a WHERE the index scan has an Index Cond.
    "an order by an index gives under a where is the index scan": (
        "RP-1066",
        _ANALYSED,
        "explain select * from k where a < 50 order by a",
        [
            "Index Scan using k_pkey on k  (cost=0.28..9.13 rows=49 width=7)",
            "  Index Cond: (a < 50)",
        ],
    ),
    # PostgreSQL 15.20: `cost_sort` adds `disable_cost` (RP-1315).
    "a sort under enable sort off carries the disable cost": (
        "RP-1315",
        _ANALYSED + ["set enable_sort = off"],
        "explain select * from e order by a",
        [
            "Sort  (cost=10000000064.83..10000000067.33 rows=1000 width=7)",
            "  Sort Key: a",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (found while working RP-1066): the
    # Sort under a DISTINCT's Unique sorted on the ORDER BY alone; it sorts
    # on the ORDER BY then every other DISTINCT column since RP-1126.
    "a distinct sorted on a prefix sorts on every distinct column": (
        "RP-1126",
        _ANALYSED,
        "explain (costs off) select distinct b, a+1 from e order by b",
        [
            "Unique",
            "  ->  Sort",
            "        Sort Key: b, ((a + 1))",
            "        ->  Seq Scan on e",
        ],
    ),
    # PostgreSQL 15.19: the added keys are ascending whatever the ORDER
    # BY's direction, and follow it.
    "a distinct of columns sorted on a descending prefix sorts on the rest ascending": (
        "RP-1126",
        _ANALYSED,
        "explain (costs off) select distinct a, b from e order by b desc",
        [
            "Unique",
            "  ->  Sort",
            "        Sort Key: b DESC, a",
            "        ->  Seq Scan on e",
        ],
    ),
    # PostgreSQL 15.19: a key on a computed entry, by name, and an entry
    # listed twice adds it once.
    "a distinct sorted on a computed entry sorts on the rest after it": (
        "RP-1126",
        _ANALYSED,
        "explain (costs off) select distinct b, upper(b), a, b from e order by upper(b)",
        [
            "Unique",
            "  ->  Sort",
            "        Sort Key: (upper(b)), b, a",
            "        ->  Seq Scan on e",
        ],
    ),
    "a distinct sorted on an output name sorts on the rest after it": (
        "RP-1126",
        _ANALYSED,
        "explain (costs off) select distinct b, a+1 as c from e order by c",
        [
            "Unique",
            "  ->  Sort",
            "        Sort Key: ((a + 1)), b",
            "        ->  Seq Scan on e",
        ],
    ),
    "a distinct star sorted on a column sorts on every column": (
        "RP-1126",
        _ANALYSED,
        "explain (costs off) select distinct * from e order by b",
        [
            "Unique",
            "  ->  Sort",
            "        Sort Key: b, a",
            "        ->  Seq Scan on e",
        ],
    ),
    # PostgreSQL 15.19 (found while working RP-1126): a NULLS placement
    # other than the direction's default is part of the Sort Key.
    "a sort key prints a nulls placement that is not the default": (
        "RP-1292",
        _ANALYSED,
        "explain (costs off) select b from e order by b desc nulls last",
        [
            "Sort",
            "  Sort Key: b DESC NULLS LAST",
            "  ->  Seq Scan on e",
        ],
    ),
    "an ascending sort key prints nulls first": (
        "RP-1292",
        _ANALYSED,
        "explain (costs off) select b from e order by b nulls first",
        [
            "Sort",
            "  Sort Key: b NULLS FIRST",
            "  ->  Seq Scan on e",
        ],
    ),
    # Priced since RP-1036.
    "a sort on a computed key under a computed select list is priced": (
        "RP-1036:fixed",
        _ANALYSED,
        "explain select a+1 from k order by a+1",
        [
            "Sort  (cost=67.33..69.83 rows=1000 width=4)",
            "  Sort Key: ((a + 1))",
            "  ->  Seq Scan on k  (cost=0.00..17.50 rows=1000 width=4)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the inner side is unique whichever
    # order the FROM writes the tables in.
    "a hash join written inner side first is inner unique": (
        "RP-1030",
        _ANALYSED,
        "explain verbose select * from k join e on e.a = k.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=14)",
            "  Output: k.a, k.b, e.a, e.b",
            "  Inner Unique: true",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        Output: k.a, k.b",
            "        ->  Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: k.a, k.b",
        ],
    ),
    # Measured on PostgreSQL 15.19: under VERBOSE a structured format names
    # a scan's schema (`ExplainScanTarget`).
    "a structured verbose scan names its schema": (
        "RP-1031",
        _ANALYSED,
        "explain (verbose, costs off, format json) select * from e",
        [
            '[\n  {\n    "Plan": {\n      "Node Type": "Seq Scan",\n'
            '      "Parallel Aware": false,\n      "Async Capable": false,\n'
            '      "Relation Name": "e",\n      "Schema": "public",\n'
            '      "Alias": "e",\n      "Output": ["a", "b"]\n'
            "    }\n  }\n]"
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-966): a Limit over the Sort prints
    # the targetlist too, the ORDER BY column the select list lacks
    # included, and the key keeps its direction. Priced since RP-1025: a
    # bounded Sort over the scan, the key a resjunk column of it.
    "explain verbose of a limit over a descending sort": (
        "RP-1025",
        _ANALYSED,
        "explain verbose select a from k where a > 5 order by b desc limit 3",
        [
            "Limit  (cost=30.36..30.37 rows=3 width=7)",
            "  Output: a, b",
            "  ->  Sort  (cost=30.36..32.85 rows=995 width=7)",
            "        Output: a, b",
            "        Sort Key: k.b DESC",
            "        ->  Seq Scan on public.k  (cost=0.00..17.50 rows=995 width=7)",
            "              Output: a, b",
            "              Filter: (k.a > 5)",
        ],
    ),
    "explain verbose of a sort over an aliased scan": (
        "RP-966:fixed",
        _ANALYSED,
        "explain verbose select * from k x where a > 5 order by x.b",
        [
            "Sort  (cost=67.04..69.53 rows=995 width=7)",
            "  Output: a, b",
            "  Sort Key: x.b",
            "  ->  Seq Scan on public.k x  (cost=0.00..17.50 rows=995 width=7)",
            "        Output: a, b",
            "        Filter: (x.a > 5)",
        ],
    ),
    # Split from RP-354 and fixed: a `<>` whose operands differ in type
    # after a cast compares through PostgreSQL's cross-type operator
    # (`int48ne`), its cast operand an expression with no statistics;
    # before, the nested loop printed zeros.
    "nested loop left join with a cross-type inequality into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a <> k.a::bigint",
        [
            "Nested Loop Left Join  (cost=0.28..11142.50 rows=333000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..7.81 rows=332 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (e.a <> (a)::bigint)",
        ],
    ),
    "nested loop left join with a narrowing cast's inequality into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a::smallint <> k.a",
        [
            "Nested Loop Left Join  (cost=0.28..11152.50 rows=333000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..7.81 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: ((e.a)::smallint <> a)",
        ],
    ),
    "nested loop with a cross-type inequality": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, e e2 where e.a <> e2.a::bigint",
        [
            "Nested Loop  (cost=0.00..17532.50 rows=999000 width=14)",
            "  Join Filter: (e.a <> (e2.a)::bigint)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: two integer columns of different types
    # compare through the cross-type operator, `eqjoinsel` over both
    # columns' statistics, their common values matched by value.
    "nested loop over integer columns of two types": (
        "RP-329",
        _ANALYSED_INTS,
        "explain select * from e, h where e.a <> h.a",
        [
            "Nested Loop  (cost=0.00..15033.50 rows=999000 width=17)",
            "  Join Filter: (e.a <> h.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..21.00 rows=1000 width=10)",
            "        ->  Seq Scan on h  (cost=0.00..16.00 rows=1000 width=10)",
        ],
    ),
    "nested loop left join over integer columns of two types": (
        "RP-329",
        _ANALYSED_INTS,
        "explain select * from e left join h on e.a <> h.s",
        [
            "Nested Loop Left Join  (cost=0.00..15033.50 rows=999000 width=17)",
            "  Join Filter: (e.a <> h.s)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..21.00 rows=1000 width=10)",
            "        ->  Seq Scan on h  (cost=0.00..16.00 rows=1000 width=10)",
        ],
    ),
    "nested loop over common values of two integer types": (
        "RP-329",
        _ANALYSED_INTS,
        "explain select * from r, r8 where r.a <> r8.a",
        [
            "Nested Loop  (cost=0.00..15033.50 rows=900000 width=14)",
            "  Join Filter: (r.a <> r8.a)",
            "  ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Materialize  (cost=0.00..21.00 rows=1000 width=10)",
            "        ->  Seq Scan on r8  (cost=0.00..16.00 rows=1000 width=10)",
        ],
    ),
    "nested loop left join over integer columns of two types into an index": (
        "RP-329",
        _ANALYSED_INTS,
        "explain select * from h left join k on h.a < k.a and h.s <> k.a",
        [
            "Nested Loop Left Join  (cost=0.28..10321.00 rows=333000 width=17)",
            "  ->  Seq Scan on h  (cost=0.00..16.00 rows=1000 width=10)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=333 width=7)",
            "        Index Cond: (a > h.a)",
            "        Filter: (h.s <> a)",
        ],
    ),
    # Split from RP-354 and fixed: a `<>` no operator takes as its
    # operands' types is resolved by coercing one (`int4 <> numeric` is
    # `numeric <> numeric`), the coerced column an expression with no
    # statistics and its cast's function one call a row; before, the
    # nested loop printed zeros.
    "nested loop left join with a coerced inequality into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a <> k.a::numeric",
        [
            "Nested Loop Left Join  (cost=0.28..11975.00 rows=331667 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.64 rows=332 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: ((e.a)::numeric <> (a)::numeric)",
        ],
    ),
    # IS DISTINCT FROM resolves its `=` the same way (`make_distinct_op`).
    "nested loop left join with a coerced is distinct from into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a is distinct from k.a::numeric",
        [
            "Nested Loop Left Join  (cost=0.28..11975.00 rows=331667 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.64 rows=332 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: ((e.a)::numeric IS DISTINCT FROM (a)::numeric)",
        ],
    ),
    # A cast operand coerced again: two calls a row on that side.
    "nested loop left join with a cast operand coerced again": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a::bigint <> k.a::numeric",
        [
            "Nested Loop Left Join  (cost=0.28..12807.50 rows=331667 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..9.47 rows=332 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (((e.a)::bigint)::numeric <> (a)::numeric)",
        ],
    ),
    "nested loop with a coerced inequality": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, k where e.a <> k.a::numeric",
        [
            "Nested Loop  (cost=0.00..20032.50 rows=995000 width=14)",
            "  Join Filter: ((e.a)::numeric <> (k.a)::numeric)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Two bare columns with no operator between their types: the integer
    # one is coerced (`float8ne`), the double precision one keeps its
    # statistics.
    "nested loop over an integer and a double precision column": (
        "RP-329",
        _ANALYSED_FLOAT,
        "explain select * from e, f where e.a <> f.x",
        [
            "Nested Loop  (cost=0.00..8774.25 rows=499000 width=19)",
            "  Join Filter: ((e.a)::double precision <> f.x)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..10.50 rows=500 width=12)",
            "        ->  Seq Scan on f  (cost=0.00..8.00 rows=500 width=12)",
        ],
    ),
    "nested loop left join coercing the indexed side's key": (
        "RP-329",
        _ANALYSED_FLOAT,
        "explain select * from f left join k on f.y < k.a and f.x <> k.a",
        [
            "Nested Loop Left Join  (cost=0.28..5591.75 rows=166333 width=19)",
            "  ->  Seq Scan on f  (cost=0.00..8.00 rows=500 width=12)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..7.85 rows=332 width=7)",
            "        Index Cond: (a > f.y)",
            "        Filter: (f.x <> (a)::double precision)",
        ],
    ),
    # A LEFT join's ON conjunct over its nullable side alone beside an
    # inequality into that side's index is the parameterized scan's Filter,
    # checked on each row it fetches (RP-918, fixed).
    "nested loop left join with an on restriction of its nullable side": (
        "RP-918",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and k.a <> 2",
        [
            "Nested Loop Left Join  (cost=0.28..10320.00 rows=333000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (a <> 2)",
        ],
    ),
    # The same over another column of the side, and in an inner join,
    # whose one-table ON conjunct is the scan's restriction (RP-918).
    "nested loop left join with an on restriction of another nullable column": (
        "RP-918",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and k.b <> 'v2'",
        [
            "Nested Loop Left Join  (cost=0.28..9990.00 rows=300000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=300 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (b <> 'v2'::text)",
        ],
    ),
    "nested loop into an index with a restriction of the inner side": (
        "RP-918",
        _ANALYSED,
        "explain select * from e join k on e.a < k.a and k.a <> 2",
        [
            "Nested Loop  (cost=0.28..10320.00 rows=333000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
            "        Filter: (a <> 2)",
        ],
    ),
    # A bound of the inner side's own on its indexed key joins the
    # parameterized scan's Index Cond (RP-979, fixed; found while working
    # RP-918).
    "nested loop into an index with a range of the inner side": (
        "RP-979:fixed",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and k.a > 2",
        [
            "Nested Loop Left Join  (cost=0.28..10320.00 rows=332667 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=333 width=7)",
            "        Index Cond: ((a > e.a) AND (a > 2))",
        ],
    ),
    # A join of two tables never analysed is priced from their default
    # sizes and `get_variable_numdistinct`'s defaults (RP-1019): the unique
    # key's side hashed ...
    "hash join of two tables never analysed": (
        "RP-1019:fixed",
        _NEVER_ANALYSED,
        "explain select * from k, e where k.a = e.a",
        [
            "Hash Join  (cost=38.58..64.62 rows=1270 width=72)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
            "  ->  Hash  (cost=22.70..22.70 rows=1270 width=36)",
            "        ->  Seq Scan on k  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # ... and over two keys of the 200 default a merge join, its
    # `mergejoinscansel` reading both inputs whole and its 8064.5 rows
    # rounded to even (`clamp_row_est`'s `rint`).
    "merge join of two tables never analysed": (
        "RP-1019:fixed",
        _NEVER_ANALYSED,
        "explain select * from e join k on e.b = k.b",
        [
            "Merge Join  (cost=176.34..303.67 rows=8064 width=72)",
            "  Merge Cond: (e.b = k.b)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: k.b",
            "        ->  Seq Scan on k  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # ... and two of them, their range's selectivity the scan's (RP-979).
    "nested loop into an index with two bounds of the inner side": (
        "RP-979:fixed",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and k.a > 2 and k.a < 900",
        [
            "Nested Loop Left Join  (cost=0.28..10047.50 rows=299000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..7.04 rows=299 width=7)",
            "        Index Cond: ((a > e.a) AND (a > 2) AND (a < 900))",
        ],
    ),
    # Fixed (RP-916): a parameterized index scan under an outer side with
    # few distinct values is cached by a Memoize (`get_memoize_path`,
    # `cost_memoize_rescan`); before, the Index Scan sat under the join
    # uncached at `cost=0.28..9487.50`.
    "nested loop into an index under an outer side of few values": (
        "RP-916",
        _ANALYSED_INTS,
        "explain select * from r left join k on r.a < k.a",
        [
            "Nested Loop Left Join  (cost=0.29..4256.67 rows=333333 width=11)",
            "  ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Memoize  (cost=0.29..6.15 rows=333 width=7)",
            "        Cache Key: r.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "              Index Cond: (a > r.a)",
        ],
    ),
    # A Memoize is planned under COSTS OFF as with costs.
    "a memoize over a nested loop's index scan, costs off": (
        "RP-916",
        _ANALYSED_INTS,
        "explain (costs off) select * from r left join k on r.a < k.a",
        [
            "Nested Loop Left Join",
            "  ->  Seq Scan on r",
            "  ->  Memoize",
            "        Cache Key: r.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a > r.a)",
        ],
    ),
    # Its cache under ANALYZE: a miss for each of r.a's ten values, the
    # scan run once for each, and its memory every entry's and row's
    # (`EMPTY_ENTRY_MEMORY_BYTES`, `CACHE_TUPLE_BYTES`).
    "analyze of a memoize over a nested loop's index scan": (
        "RP-916",
        _ANALYSED_INTS,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from r left join k on r.a < k.a",
        [
            "Nested Loop Left Join (actual rows=995500 loops=1)",
            "  ->  Seq Scan on r (actual rows=1000 loops=1)",
            "  ->  Memoize (actual rows=996 loops=1000)",
            "        Cache Key: r.a",
            "        Cache Mode: binary",
            "        Hits: 990  Misses: 10  Evictions: 0  Overflows: 0  Memory Usage: 380kB",
            "        ->  Index Scan using k_pkey on k (actual rows=996 loops=10)",
            "              Index Cond: (a > r.a)",
        ],
    ),
    # Over an index-only scan, the heap fetched on a miss only.
    "analyze of a memoize over an index only scan": (
        "RP-916",
        _ANALYSED_INTS,
        "explain (analyze, costs off, timing off, summary off)"
        " select r.a from r, k where r.a < k.a",
        [
            "Nested Loop (actual rows=995500 loops=1)",
            "  ->  Seq Scan on r (actual rows=1000 loops=1)",
            "  ->  Memoize (actual rows=996 loops=1000)",
            "        Cache Key: r.a",
            "        Cache Mode: binary",
            "        Hits: 990  Misses: 10  Evictions: 0  Overflows: 0  Memory Usage: 351kB",
            "        ->  Index Only Scan using k_pkey on k (actual rows=996 loops=10)",
            "              Index Cond: (a > r.a)",
            "              Heap Fetches: 9955",
        ],
    ),
    # Structured: the key one text, the counts as fields.
    "analyze of a memoize over a nested loop's index scan, json": (
        "RP-916",
        _ANALYSED_INTS,
        "explain (analyze, costs off, timing off, summary off, format json)"
        " select * from r left join k on r.a < k.a",
        [
            '[\n  {\n    "Plan": {\n      "Node Type": "Nested Loop",\n'
            '      "Parallel Aware": false,\n      "Async Capable": false,\n'
            '      "Join Type": "Left",\n      "Actual Rows": 995500,\n'
            '      "Actual Loops": 1,\n      "Inner Unique": false,\n'
            '      "Plans": [\n        {\n          "Node Type": "Seq Scan",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n          "Relation Name": "r",\n'
            '          "Alias": "r",\n          "Actual Rows": 1000,\n'
            '          "Actual Loops": 1\n        },\n        {\n'
            '          "Node Type": "Memoize",\n'
            '          "Parent Relationship": "Inner",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n          "Actual Rows": 996,\n'
            '          "Actual Loops": 1000,\n          "Cache Key": "r.a",\n'
            '          "Cache Mode": "binary",\n          "Cache Hits": 990,\n'
            '          "Cache Misses": 10,\n          "Cache Evictions": 0,\n'
            '          "Cache Overflows": 0,\n          "Peak Memory Usage": 380,\n'
            '          "Plans": [\n            {\n'
            '              "Node Type": "Index Scan",\n'
            '              "Parent Relationship": "Outer",\n'
            '              "Parallel Aware": false,\n'
            '              "Async Capable": false,\n'
            '              "Scan Direction": "Forward",\n'
            '              "Index Name": "k_pkey",\n'
            '              "Relation Name": "k",\n              "Alias": "k",\n'
            '              "Actual Rows": 996,\n              "Actual Loops": 10,\n'
            '              "Index Cond": "(a > r.a)",\n'
            '              "Rows Removed by Index Recheck": 0\n            }\n'
            '          ]\n        }\n      ]\n    },\n    "Triggers": [\n    ]\n'
            "  }\n]",
        ],
    ),
    # Found while working RP-916: a parameterized index scan's structured
    # ANALYZE prints its zero recheck count.
    "analyze of a nested loop's parameterized index scan, json": (
        "RP-916",
        _ANALYSED + ["set enable_memoize = off"],
        "explain (analyze, costs off, timing off, summary off, format json)"
        " select * from e left join k on e.a < k.a",
        [
            '[\n  {\n    "Plan": {\n      "Node Type": "Nested Loop",\n'
            '      "Parallel Aware": false,\n      "Async Capable": false,\n'
            '      "Join Type": "Left",\n      "Actual Rows": 499501,\n'
            '      "Actual Loops": 1,\n      "Inner Unique": false,\n'
            '      "Plans": [\n        {\n          "Node Type": "Seq Scan",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n          "Relation Name": "e",\n'
            '          "Alias": "e",\n          "Actual Rows": 1000,\n'
            '          "Actual Loops": 1\n        },\n        {\n'
            '          "Node Type": "Index Scan",\n'
            '          "Parent Relationship": "Inner",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n'
            '          "Scan Direction": "Forward",\n'
            '          "Index Name": "k_pkey",\n          "Relation Name": "k",\n'
            '          "Alias": "k",\n          "Actual Rows": 500,\n'
            '          "Actual Loops": 1000,\n'
            '          "Index Cond": "(a > e.a)",\n'
            '          "Rows Removed by Index Recheck": 0\n        }\n      ]\n'
            '    },\n    "Triggers": [\n    ]\n  }\n]',
        ],
    ),
    # Each moved clause's outer operand is a key, of its own type; two
    # Vars of one table are at most a tenth of its rows (`estimate_num_groups`).
    "a memoize keyed by two columns of other types": (
        "RP-916",
        _ANALYSED_INTS,
        "explain select * from r8 left join k on r8.a < k.a and r8.s > k.a",
        [
            "Nested Loop Left Join  (cost=0.29..1648.71 rows=111111 width=17)",
            "  ->  Seq Scan on r8  (cost=0.00..16.00 rows=1000 width=10)",
            "  ->  Memoize  (cost=0.29..2.54 rows=111 width=7)",
            "        Cache Key: r8.a, r8.s",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..2.53 rows=111 width=7)",
            "              Index Cond: ((a > r8.a) AND (a < r8.s))",
        ],
    ),
    # A clause the index qual implies still keys the cache.
    "a memoize keyed twice by one column": (
        "RP-916",
        _ANALYSED_INTS,
        "explain select * from r left join k on r.a < k.a and r.a <> k.a",
        [
            "Nested Loop Left Join  (cost=0.29..4265.82 rows=333000 width=11)",
            "  ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Memoize  (cost=0.29..6.99 rows=333 width=7)",
            "        Cache Key: r.a, r.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..6.98 rows=333 width=7)",
            "              Index Cond: (a > r.a)",
        ],
    ),
    # An expression's distinct count is its Vars'.
    "a memoize keyed by an expression of the outer side": (
        "RP-916",
        _ANALYSED_INTS,
        "explain select * from r, k where r.a + 1 < k.a",
        [
            "Nested Loop  (cost=0.29..4256.70 rows=333333 width=11)",
            "  ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Memoize  (cost=0.29..6.15 rows=333 width=7)",
            "        Cache Key: (r.a + 1)",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "              Index Cond: (a > (r.a + 1))",
        ],
    ),
    # A call inside the key, its `procost` the index scan's startup.
    "a memoize keyed by arithmetic over a call": (
        "RP-916",
        _ANALYSED,
        "explain select * from e, k where length(e.b) + 1 < k.a",
        [
            "Nested Loop  (cost=0.29..4256.73 rows=333333 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Memoize  (cost=0.29..6.16 rows=333 width=7)",
            "        Cache Key: (length(e.b) + 1)",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..6.15 rows=333 width=7)",
            "              Index Cond: (a > (length(e.b) + 1))",
        ],
    ),
    # A key of as many values as calls is cheaper uncached.
    "no memoize over an outer side of distinct calls": (
        "RP-916",
        _ANALYSED,
        "explain select * from e, k where abs(e.a) < k.a",
        [
            "Nested Loop  (cost=0.28..9490.00 rows=333333 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > abs(e.a))",
        ],
    ),
    # `enable_memoize` off: none.
    "no memoize with enable_memoize off": (
        "RP-916",
        _ANALYSED_INTS + ["set enable_memoize = off"],
        "explain select * from r, k where r.a < k.a",
        [
            "Nested Loop  (cost=0.28..9487.50 rows=333333 width=11)",
            "  ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > r.a)",
        ],
    ),
    # Still open: a comparison of real and double precision is the
    # cross-type operator (`float48ne`), printed with no cast.
    "comparison of real and double precision": (
        "RP-917",
        ["create table fr (r real, f float8)"],
        "explain (costs off) select * from fr where r <> f",
        [
            "Seq Scan on fr",
            "  Filter: (r <> f)",
        ],
    ),
    # A real meeting a double precision, a numeric or an integer is taken
    # as it is by the cross-type float48 operators; the other side is cast
    # (measured on PostgreSQL 15.19, RP-917).
    "a real compared with a numeric constant": (
        "RP-917",
        ["create table fr (r real, f float8, i int, n numeric)"],
        "explain (costs off) select * from fr where r < 1.5",
        [
            "Seq Scan on fr",
            "  Filter: (r < '1.5'::double precision)",
        ],
    ),
    "a real plus an integer": (
        "RP-917",
        ["create table fr (r real, f float8, i int, n numeric)"],
        "explain (costs off) select * from fr where r + i > 1",
        [
            "Seq Scan on fr",
            "  Filter: ((r + (i)::double precision) > '1'::double precision)",
        ],
    ),
    "a real times a double compared with a numeric": (
        "RP-917",
        ["create table fr (r real, f float8, i int, n numeric)"],
        "explain (costs off) select * from fr where r * f > n",
        [
            "Seq Scan on fr",
            "  Filter: ((r * f) > (n)::double precision)",
        ],
    ),
    # Split from RP-354 and fixed: an ON conjunct over the preserved side
    # that is a pattern match is one operator of the Join Filter, its
    # selectivity `patternsel` over the column's statistics; before, the
    # join printed zeros.
    "nested loop left join with a pattern over its preserved side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.b like 'v1%'",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=99900 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.b ~~ 'v1%'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "nested loop left join with a negated ilike over its preserved side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.b not ilike 'V1%'",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=899100 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.b !~~* 'V1%'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "nested loop left join into an index with a pattern over its preserved side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.b like 'v1%'",
        [
            "Nested Loop Left Join  (cost=0.28..10320.00 rows=33333 width=14)",
            "  Join Filter: (e.b ~~ 'v1%'::text)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    "nested loop left join with a pattern in an or over its preserved side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and (e.b like 'v1%' or e.a > 5)",
        [
            "Nested Loop Left Join  (cost=0.00..20032.50 rows=994505 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND ((e.b ~~ 'v1%'::text) OR (e.a > 5)))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a join of three tables by inequalities,
    # in the order PostgreSQL's search over the three keeps, is two
    # priced Nested Loops; before, both printed zeros.
    "nested loop of three relations": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a < e3.a",
        [
            "Nested Loop  (cost=0.00..5015045.00 rows=111111000 width=21)",
            "  Join Filter: (e2.a < e3.a)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: each join's width is the columns read
    # above it -- the select list's, and a clause's to the table above.
    "nested loop of three relations reading one column": (
        "RP-329",
        _ANALYSED,
        "explain select e.a from e join e e2 on e.a < e2.a join e e3 on e2.a < e3.a",
        [
            "Nested Loop  (cost=0.00..5015045.00 rows=111111000 width=4)",
            "  Join Filter: (e2.a < e3.a)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=8)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Split from RP-354 and fixed: the lower join reads its second table
    # outer where that is cheaper, and the two-table joins are weighed in
    # FROM order (`zs` with `e3` is built second and costs the same).
    "nested loop of three relations with the lower join reordered": (
        "RP-329",
        _ANALYSED_SMALL,
        "explain select * from zs join e on e.a < zs.a join e e3 on e.a < e3.a",
        [
            "Nested Loop  (cost=0.00..50178.62 rows=1111000 width=20)",
            "  Join Filter: (e.a < e3.a)",
            "  ->  Nested Loop  (cost=0.00..166.12 rows=3333 width=13)",
            "        Join Filter: (e.a < zs.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..1.15 rows=10 width=6)",
            "              ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=6)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a WHERE over one table is its scan's
    # Filter, which shrinks it to the inner of the join below.
    "nested loop of three relations with a where on one": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a < e3.a where e.a > 5",
        [
            "Nested Loop  (cost=0.00..4989982.49 rows=110555667 width=21)",
            "  Join Filter: (e2.a < e3.a)",
            "  ->  Nested Loop  (cost=0.00..14959.99 rows=331667 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..22.48 rows=995 width=7)",
            "              ->  Seq Scan on e  (cost=0.00..17.50 rows=995 width=7)",
            "                    Filter: (a > 5)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Fixed: PostgreSQL joins the two tables the cheaper clause links
    # first and puts the third on top; the tables joined as written, and
    # the plan printed zeros.
    "nested loop of three relations joined in another order": (
        "RP-919:fixed",
        _ANALYSED_SMALL,
        "explain select * from e join e e3 on e.a < e3.a join zs on e3.a > zs.a",
        [
            "Nested Loop  (cost=0.00..50178.62 rows=1111110 width=20)",
            "  Join Filter: (e.a < e3.a)",
            "  ->  Nested Loop  (cost=0.00..166.12 rows=3333 width=13)",
            "        Join Filter: (e3.a > zs.a)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..1.15 rows=10 width=6)",
            "              ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=6)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Fixed: a comma join's WHERE clause over two tables is the Join
    # Filter of the join that first holds both, and the chain is priced;
    # before, every one was the top join's and the plan printed zeros.
    "nested loop of three relations by a where": (
        "RP-919:fixed",
        _ANALYSED,
        "explain select * from e, e e2, e e3 where e.a < e2.a and e2.a < e3.a",
        [
            "Nested Loop  (cost=0.00..5015045.00 rows=111111000 width=21)",
            "  Join Filter: (e2.a < e3.a)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Fixed: the upper join's clauses print in the order of the lower
    # join's tables' join lists (`build_joinrel_restrictlist`), the clause
    # to `e` before the one to `e2`; before, as the ON wrote them.
    "nested loop of three relations with two clauses above": (
        "RP-920",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a < e3.a and e.a < e3.a",
        [
            "Nested Loop  (cost=0.00..5848377.50 rows=37037000 width=21)",
            "  Join Filter: ((e.a < e3.a) AND (e2.a < e3.a))",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: an inequality on an index's second
    # column is its Index Cond, the whole index read each loop; before,
    # the join printed zeros.
    "nested loop into a later column of an index": (
        "RP-329",
        _ANALYSED_COMPOSITE,
        "explain select * from e, c2 where e.a < c2.y",
        [
            "Nested Loop  (cost=0.28..14490.00 rows=333333 width=15)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Only Scan using c2_xy on c2  (cost=0.28..11.14 rows=333 width=8)",
            "        Index Cond: (y > e.a)",
        ],
    ),
    # Split from RP-354 and fixed: a key one index leads with and another
    # holds second is two parameterized paths, PostgreSQL keeping the
    # cheaper (the one leading with it, which bounds its scan); before, the
    # join printed zeros.
    "nested loop into a column two indexes hold": (
        "RP-329",
        _ANALYSED_TWO_INDEXES,
        "explain select * from e, c4 where e.a < c4.y",
        [
            "Nested Loop  (cost=0.28..9487.50 rows=333333 width=15)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using c4_y on c4  (cost=0.28..6.14 rows=333 width=8)",
            "        Index Cond: (y > e.a)",
        ],
    ),
    # Split from RP-354 and fixed: a join of three tables whose upper
    # clause is a `<>` is priced as one of `<`, its selectivity
    # `neqjoinsel`'s; before, the join printed zeros.
    "nested loop of three relations with a <> above": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a <> e3.a",
        [
            "Nested Loop  (cost=0.00..5015045.00 rows=332999667 width=21)",
            "  Join Filter: (e2.a <> e3.a)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a join of four tables, three Nested
    # Loops, `standard_join_search` weighing the bushy join of two pairs
    # too; before, the join printed zeros.
    "nested loop of four relations": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a < e3.a"
        " join e e4 on e3.a < e4.a",
        [
            "Nested Loop  (cost=0.00..1671680062.50 rows=37037000000 width=28)",
            "  Join Filter: (e3.a < e4.a)",
            "  ->  Nested Loop  (cost=0.00..5015045.00 rows=111111000 width=21)",
            "        Join Filter: (e2.a < e3.a)",
            "        ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "              Join Filter: (e.a < e2.a)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "              ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "                    ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e4  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: three tables joined by `<>` alone, both
    # joins `neqjoinsel`'s.
    "nested loop of three relations by <> alone": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a <> e2.a join e e3 on e2.a <> e3.a",
        [
            "Nested Loop  (cost=0.00..15000050.00 rows=998001000 width=21)",
            "  Join Filter: (e2.a <> e3.a)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=999000 width=14)",
            "        Join Filter: (e.a <> e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a join of three tables whose upper `<>`
    # casts both operands, each an expression with no statistics
    # (`neqjoinsel` over `get_variable_numdistinct`'s default of 200);
    # before, the join printed zeros.
    "nested loop of three relations with a coerced <> above": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a"
        " join e e3 on e2.a::numeric <> e3.a::numeric",
        [
            "Nested Loop  (cost=0.00..6681710.00 rows=331666335 width=21)",
            "  Join Filter: ((e2.a)::numeric <> (e3.a)::numeric)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # One operand coerced for its operator (`int4 <> numeric` is
    # `numeric <> numeric`).
    "nested loop of three relations with a <> above coercing one operand": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a <> e3.a::numeric",
        [
            "Nested Loop  (cost=0.00..6681710.00 rows=331666335 width=21)",
            "  Join Filter: ((e2.a)::numeric <> (e3.a)::numeric)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # A cast operand against an analysed column, through the cross-type
    # `int84ne`: `eqjoinsel` takes the larger distinct count, the column's
    # 1,000.
    "nested loop of three relations with a <> above casting one operand": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a::bigint <> e3.a",
        [
            "Nested Loop  (cost=0.00..5848377.50 rows=332999667 width=21)",
            "  Join Filter: ((e2.a)::bigint <> e3.a)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a join of three tables, the third
    # indexed, its Index Scan parameterized by the lower join's row under a
    # Memoize -- `get_loop_count` the parameterizing table's own rows, the
    # Memoize's calls the lower join's; before, every node printed zeros.
    "nested loop of three relations into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join k on e2.a < k.a",
        [
            "Nested Loop  (cost=0.29..2404325.85 rows=111111000 width=21)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Memoize  (cost=0.29..6.15 rows=333 width=7)",
            "        Cache Key: e2.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "              Index Cond: (a > e2.a)",
        ],
    ),
    # Split from RP-354 and fixed: the same over small tables, whose
    # Memoize caches the scan; four tables, the last indexed; a `<>` moved
    # into the scan with the index qual (its operand twice in the cache
    # key); and two indexed tables each parameterized by the first.
    "nested loop of three small relations into a memoized index": (
        "RP-329",
        _ANALYSED_INDEXED_SMALL,
        "explain select * from z join z z2 on z.a < z2.a join kz on z2.a < kz.a",
        [
            "Nested Loop  (cost=0.15..45.74 rows=1330 width=18)",
            "  ->  Nested Loop  (cost=0.00..8.45 rows=133 width=12)",
            "        Join Filter: (z.a < z2.a)",
            "        ->  Seq Scan on z  (cost=0.00..1.20 rows=20 width=6)",
            "        ->  Materialize  (cost=0.00..1.30 rows=20 width=6)",
            "              ->  Seq Scan on z z2  (cost=0.00..1.20 rows=20 width=6)",
            "  ->  Memoize  (cost=0.15..0.92 rows=10 width=6)",
            "        Cache Key: z2.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using kz_pkey on kz  (cost=0.14..0.91 rows=10 width=6)",
            "              Index Cond: (a > z2.a)",
        ],
    ),
    "nested loop of four relations into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a join e e3 on e2.a < e3.a"
        " join k on e3.a < k.a",
        [
            "Nested Loop  (cost=0.29..799404034.34 rows=37037000000 width=28)",
            "  ->  Nested Loop  (cost=0.00..5015045.00 rows=111111000 width=21)",
            "        Join Filter: (e2.a < e3.a)",
            "        ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=14)",
            "              Join Filter: (e.a < e2.a)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "              ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "                    ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Memoize  (cost=0.29..6.15 rows=333 width=7)",
            "        Cache Key: e3.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "              Index Cond: (a > e3.a)",
        ],
    ),
    "nested loop of three relations into an index with a <> in its scan": (
        "RP-329",
        _ANALYSED_INDEXED_SMALL,
        "explain select * from z join z z2 on z.a < z2.a join kz on z2.a < kz.a and z2.a <> kz.a",
        [
            "Nested Loop  (cost=0.15..46.26 rows=1286 width=18)",
            "  ->  Nested Loop  (cost=0.00..8.45 rows=133 width=12)",
            "        Join Filter: (z.a < z2.a)",
            "        ->  Seq Scan on z  (cost=0.00..1.20 rows=20 width=6)",
            "        ->  Materialize  (cost=0.00..1.30 rows=20 width=6)",
            "              ->  Seq Scan on z z2  (cost=0.00..1.20 rows=20 width=6)",
            "  ->  Memoize  (cost=0.15..0.95 rows=10 width=6)",
            "        Cache Key: z2.a, z2.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using kz_pkey on kz  (cost=0.14..0.94 rows=10 width=6)",
            "              Index Cond: (a > z2.a)",
        ],
    ),
    "nested loop of three relations into two indexes": (
        "RP-329",
        _ANALYSED_INDEXED_SMALL,
        "explain select * from z join kz on z.a < kz.a join kz kz2 on z.a < kz2.a",
        [
            "Nested Loop  (cost=0.15..58.09 rows=2000 width=18)",
            "  ->  Nested Loop  (cost=0.00..11.55 rows=200 width=12)",
            "        Join Filter: (z.a < kz.a)",
            "        ->  Seq Scan on kz  (cost=0.00..1.30 rows=30 width=6)",
            "        ->  Materialize  (cost=0.00..1.30 rows=20 width=6)",
            "              ->  Seq Scan on z  (cost=0.00..1.20 rows=20 width=6)",
            "  ->  Memoize  (cost=0.15..0.92 rows=10 width=6)",
            "        Cache Key: z.a",
            "        Cache Mode: binary",
            "        ->  Index Scan using kz_pkey on kz kz2  (cost=0.14..0.91 rows=10 width=6)",
            "              Index Cond: (a > z.a)",
        ],
    ),
    # Split from RP-354 and fixed: an inequality between the inner's key
    # and a call over the outer row is its Index Cond, the call's
    # `procost` its startup (`index_other_operands_eval_cost`), under a
    # Memoize keyed by the call, whose distinct count is its Var's; before,
    # the nested loop printed zeros.
    "nested loop into an index bounded by a call of the outer side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e, k where length(e.b) < k.a",
        [
            "Nested Loop  (cost=0.29..4256.70 rows=333333 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Memoize  (cost=0.29..6.15 rows=333 width=7)",
            "        Cache Key: length(e.b)",
            "        Cache Mode: binary",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "              Index Cond: (a > length(e.b))",
        ],
    ),
    # Split from RP-354 and fixed: a LEFT join's ON conjunct over its
    # preserved side that is an IN list of constants, one array constant
    # (`scalararraysel`) whose operator `cost_qual_eval` charges over half
    # its elements; before, the nested loop printed zeros. One element is
    # the plain operator.
    "a left join's on conjunct over the preserved side is an in list": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a in (1, 2, 3)",
        [
            "Nested Loop Left Join  (cost=0.00..18782.50 rows=2997 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a = ANY ('{1,2,3}'::integer[])))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join's on conjunct over the preserved side is a not in list": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a not in (1, 2, 3)",
        [
            "Nested Loop Left Join  (cost=0.00..18782.50 rows=996003 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a <> ALL ('{1,2,3}'::integer[])))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join's on conjunct over the preserved side is an in list of one": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a in (7)",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=1000 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a = 7))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join's on conjunct over the preserved side ors an in list": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and (e.a in (1, 2) or e.a < 3)",
        [
            "Nested Loop Left Join  (cost=0.00..20032.50 rows=3992 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND ((e.a = ANY ('{1,2}'::integer[])) OR (e.a < 3)))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: an IN list of nine or more constants is
    # hashed (`MIN_ARRAY_SIZE_FOR_HASHED_SAOP`): one hash and one
    # comparison a row, and the table's build, an element's hash each, at
    # the join's startup (`final_cost_nestloop`); before, the nested loop
    # printed zeros.
    "a left join's on conjunct over the preserved side is a hashed in list": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a"
        " and e.a in (1, 2, 3, 4, 5, 6, 7, 8, 9)",
        [
            "Nested Loop Left Join  (cost=0.02..20032.52 rows=8991 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a = ANY ('{1,2,3,4,5,6,7,8,9}'::integer[])))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join's on conjunct over the preserved side is a hashed not in list": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a"
        " and e.a not in (1, 2, 3, 4, 5, 6, 7, 8, 9)",
        [
            "Nested Loop Left Join  (cost=0.02..20032.52 rows=990009 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a <> ALL ('{1,2,3,4,5,6,7,8,9}'::integer[])))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # A NULL element is hashed into the table too (`estimate_array_length`
    # counts it): ten hashes at startup.
    "a left join's on conjunct over the preserved side is a hashed in list with a null": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a"
        " and e.a in (1, 2, 3, 4, 5, 6, 7, 8, 9, null)",
        [
            "Nested Loop Left Join  (cost=0.03..20032.53 rows=8991 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND"
            " (e.a = ANY ('{1,2,3,4,5,6,7,8,9,NULL}'::integer[])))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join's on conjunct over the preserved side is a hashed text list": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a"
        " and e.b in ('v1', 'v2', 'v3', 'v4', 'v5', 'v6', 'v7', 'v8', 'v9')",
        [
            "Nested Loop Left Join  (cost=0.02..20032.52 rows=899100 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND"
            " (e.b = ANY ('{v1,v2,v3,v4,v5,v6,v7,v8,v9}'::text[])))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The hashed list stays the join's filter over a parameterized index
    # scan of the nullable side, its table built once at the join's startup.
    "a left join into an index with a hashed in list over the preserved side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a in (1, 2, 3, 4, 5, 6, 7, 8, 9)",
        [
            "Nested Loop Left Join  (cost=0.30..11152.52 rows=3000 width=14)",
            "  Join Filter: (e.a = ANY ('{1,2,3,4,5,6,7,8,9}'::integer[]))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    # Fixed (RP-354): a LEFT join's ON conjunct over its preserved side
    # that is a regex match printed zeros; `patternsel` now estimates a
    # regex from its fixed prefix (`regex_fixed_prefix`) and the MCVs and
    # histogram entries it matches.
    "a left join's on conjunct over the preserved side is a regex match": (
        "RP-354",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.b ~ 'v1'",
        [
            "Nested Loop Left Join  (cost=0.00..17532.50 rows=99900 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.b ~ 'v1'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: a cast of a column compared with a
    # constant is an expression with no statistics (`examine_variable`),
    # its cast a function call, or an I/O conversion's output and input
    # functions, that `cost_qual_eval` charges; before, the scan or the
    # nested loop printed zeros.
    "a seq scan filter over a cast of a column": (
        "RP-329",
        _ANALYSED,
        "explain select * from e where a::text <> '5'",
        [
            "Seq Scan on e  (cost=0.00..22.50 rows=995 width=7)",
            "  Filter: ((a)::text <> '5'::text)",
        ],
    ),
    "a seq scan filter over a cast of a column by its function": (
        "RP-329",
        _ANALYSED,
        "explain select * from e where a::int8 > 5",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "  Filter: ((a)::bigint > 5)",
        ],
    ),
    "a seq scan filter over a cast of a text column": (
        "RP-329",
        _ANALYSED,
        "explain select * from e where b::int < 3",
        [
            "Seq Scan on e  (cost=0.00..22.50 rows=333 width=7)",
            "  Filter: ((b)::integer < 3)",
        ],
    ),
    "a left join's on conjunct over the preserved side is a cast equal to a constant": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a::text = '5'",
        [
            "Nested Loop Left Join  (cost=0.00..22532.50 rows=4995 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND ((e.a)::text = '5'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Two bounds on one expression are a range (`addRangeClause`).
    "a left join's on conjuncts over the preserved side bound a cast": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a"
        " and e.a::text > '5' and e.a::text < '7'",
        [
            "Nested Loop Left Join  (cost=0.00..30032.50 rows=4995 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND ((e.a)::text > '5'::text)"
            " AND ((e.a)::text < '7'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join into an index with a cast over the preserved side": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a < k.a and e.a::text <> '5'",
        [
            "Nested Loop Left Join  (cost=0.28..11985.00 rows=331667 width=14)",
            "  Join Filter: ((e.a)::text <> '5'::text)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.14 rows=333 width=7)",
            "        Index Cond: (a > e.a)",
        ],
    ),
    "a left join's on conjunct over the preserved side casts a column": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a::text <> '5'",
        [
            "Nested Loop Left Join  (cost=0.00..22532.50 rows=994005 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND ((e.a)::text <> '5'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Was printed in the ON's written order; `order_qual_clauses` puts
    # it cheapest first (RP-924, fixed).
    "a nested loop's join filter in cost order": (
        "RP-924",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a::text <> '5' and e.a = 5",
        [
            "Nested Loop Left Join  (cost=0.00..25032.50 rows=1000 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a = 5) AND ((e.a)::text <> '5'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Fixed: a binary-coercible cast (text to varchar, back to text for
    # the operator) is a RelabelType PostgreSQL strips, so the column keeps
    # its statistics and prints bare; the scan was not priced.
    "a seq scan filter over a binary-coercible cast": (
        "RP-912",
        _ANALYSED,
        "explain select * from e where b::varchar <> 'x'",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=1000 width=7)",
            "  Filter: (b <> 'x'::text)",
        ],
    ),
    "a join filter over a binary-coercible cast": (
        "RP-912",
        _ANALYSED,
        "explain select * from e, k where e.b::varchar <> k.b",
        [
            "Nested Loop  (cost=0.00..15032.50 rows=900000 width=14)",
            "  Join Filter: (e.b <> k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Fixed: an IN list of constants is one array constant, printed as
    # its literal under a join as it is on a lone scan; before, it printed
    # as an ARRAY constructor.
    "an in list in a scan filter under a join is an array constant": (
        "RP-913",
        _ANALYSED,
        "explain select * from e, k where e.a <> k.a and e.a in (1, 2, 3)",
        [
            "Nested Loop  (cost=0.00..78.76 rows=2997 width=14)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..18.77 rows=3 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..18.75 rows=3 width=7)",
            "              Filter: (a = ANY ('{1,2,3}'::integer[]))",
        ],
    ),
    # Split from RP-354 and fixed: a LEFT join with a WHERE over its
    # preserved side alone, the WHERE that side's scan Filter.
    "nested loop left join with a where": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a where e.a > 990",
        [
            "Nested Loop Left Join  (cost=0.00..185.00 rows=9990 width=14)",
            "  Join Filter: (e.a <> e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=10 width=7)",
            "        Filter: (a > 990)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Two conjuncts of the WHERE, one scan Filter estimated from both.
    "nested loop left join with a where of two conjuncts": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a where e.a > 990 and e.b = 'v1'",
        [
            "Nested Loop Left Join  (cost=0.00..47.50 rows=999 width=14)",
            "  Join Filter: (e.a <> e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "        Filter: ((a > 990) AND (b = 'v1'::text))",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # An OR of the preserved side's columns is pushed whole.
    "nested loop left join with a where of an or": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a where e.a > 990 or e.b = 'v1'",
        [
            "Nested Loop Left Join  (cost=0.00..1672.50 rows=108891 width=14)",
            "  Join Filter: (e.a <> e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=109 width=7)",
            "        Filter: ((a > 990) OR (b = 'v1'::text))",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The WHERE on the outer side, an ON conjunct on the nullable one.
    "nested loop left join with a where and a nullable-side ON conjunct": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e2.b = 'v1' where e.a > 990",
        [
            "Nested Loop Left Join  (cost=0.00..50.25 rows=999 width=14)",
            "  Join Filter: (e.a <> e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=10 width=7)",
            "        Filter: (a > 990)",
            "  ->  Materialize  (cost=0.00..18.00 rows=100 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # An inequality join, one column selected.
    "nested loop left join with a where, an inequality join": (
        "RP-329",
        _ANALYSED,
        "explain select e.a from e left join e e2 on e.a < e2.a where e.a > 990",
        [
            "Nested Loop Left Join  (cost=0.00..185.00 rows=3333 width=4)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=10 width=4)",
            "        Filter: (a > 990)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # The nullable side indexed, which a `<>` cannot use.
    "nested loop left join with a where into an indexed table": (
        "RP-329",
        _ANALYSED,
        "explain select * from e left join k on e.a <> k.a where e.a > 990",
        [
            "Nested Loop Left Join  (cost=0.00..185.00 rows=9990 width=14)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=10 width=7)",
            "        Filter: (a > 990)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Split from RP-354 and fixed: the preserved side's WHERE its index
    # scan's Index Cond, that side's cheapest path (`set_cheapest`).
    "nested loop left join with a where on an indexed outer": (
        "RP-329",
        _ANALYSED,
        "explain select * from k left join e on e.a <> k.a where k.a > 990",
        [
            "Nested Loop Left Join  (cost=0.28..175.95 rows=9990 width=14)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.45 rows=10 width=7)",
            "        Index Cond: (a > 990)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Index-only where the select list reads only the key.
    "nested loop left join with a where on an index only outer": (
        "RP-329",
        _ANALYSED,
        "explain select k.a from k left join e on e.a <> k.a where k.a > 990",
        [
            "Nested Loop Left Join  (cost=0.28..175.95 rows=9990 width=4)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.45 rows=10 width=4)",
            "        Index Cond: (a > 990)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Both sides through the index: the outer's WHERE, the inner's join.
    "nested loop left join with a where on an indexed outer into an index": (
        "RP-329",
        _ANALYSED,
        "explain select * from k left join k k2 on k.a < k2.a where k.a > 990",
        [
            "Nested Loop Left Join  (cost=0.55..142.78 rows=3333 width=14)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.45 rows=10 width=7)",
            "        Index Cond: (a > 990)",
            "  ->  Index Scan using k_pkey on k k2  (cost=0.28..10.10 rows=333 width=7)",
            "        Index Cond: (a > k.a)",
        ],
    ),
    # A WHERE the index does not win stays the Seq Scan's Filter.
    "nested loop left join with a wide where on an indexed outer": (
        "RP-329",
        _ANALYSED,
        "explain select * from k left join e on e.a <> k.a where k.a > 500",
        [
            "Nested Loop Left Join  (cost=0.00..7535.00 rows=499500 width=14)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on k  (cost=0.00..17.50 rows=500 width=7)",
            "        Filter: (a > 500)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # ------------- RP-908 a LEFT join whose WHERE keeps only unmatched rows
    # `reduce_outer_joins` makes a LEFT join whose WHERE tests the nullable
    # side's join-strict column IS NULL an anti join; it printed a Left
    # Join under that Filter, unpriced (RP-908, fixed).
    "a left join where the nullable side is null is an anti join": (
        "RP-908:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a where e2.a is null",
        [
            "Nested Loop Anti Join  (cost=0.00..65.00 rows=1 width=14)",
            "  Join Filter: (e.a <> e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The same over an equality: a Hash Anti Join (RP-908, fixed).
    "a left join on an equality where the nullable side is null is an anti join": (
        "RP-908:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e2.a is null",
        [
            "Hash Anti Join  (cost=27.50..46.25 rows=1 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # ------------- RP-980 a NOT EXISTS pulled up into an anti join
    # `convert_EXISTS_sublink_to_join` makes it the Hash Anti Join of the
    # two, the inner reading only its key (found while working RP-908).
    "a not exists over an equality is a hash anti join": (
        "RP-980",
        _ANALYSED,
        "explain select * from e where not exists (select 1 from e e2 where e2.a = e.a)",
        [
            "Hash Anti Join  (cost=27.50..46.25 rows=1 width=7)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on PostgreSQL 15.19: an outer conjunct beside the anti
    # join is its outer scan's Filter, in either spelling. Both printed
    # an unpriced plan before RP-1027.
    "a not exists beside an outer conjunct is a hash anti join": (
        "RP-1027",
        _ANALYSED,
        "explain select b from e where a > 500"
        " and not exists (select 1 from e e2 where e2.a = e.a)",
        [
            "Hash Anti Join  (cost=27.50..46.88 rows=1 width=3)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=500 width=7)",
            "        Filter: (a > 500)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a left join anti join beside an outer conjunct is a hash anti join": (
        "RP-1027",
        _ANALYSED,
        "explain select e.b from e left join e e2 on e.a = e2.a where e.a > 500 and e2.a is null",
        [
            "Hash Anti Join  (cost=27.50..46.88 rows=1 width=3)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=500 width=7)",
            "        Filter: (a > 500)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (a private cluster): an outer OR, IN
    # list or expression comparison beside the anti join is its outer
    # scan's Filter, priced (found while working RP-1027). Each printed an
    # unpriced plan before RP-1134, the third a Hash Left Join.
    "a not exists beside an outer or is a hash anti join": (
        "RP-1134",
        _ANALYSED,
        "explain select * from e where (a > 900 or a < 10)"
        " and not exists (select 1 from e e2 where e2.a = e.a)",
        [
            "Hash Anti Join  (cost=27.50..47.91 rows=1 width=7)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=108 width=7)",
            "        Filter: ((a > 900) OR (a < 10))",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a not exists beside an outer in list is a hash anti join": (
        "RP-1134",
        _ANALYSED,
        "explain select * from e where a in (1, 2, 3)"
        " and not exists (select 1 from e e2 where e2.a = e.a)",
        [
            "Hash Anti Join  (cost=27.50..46.26 rows=1 width=7)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..18.75 rows=3 width=7)",
            "        Filter: (a = ANY ('{1,2,3}'::integer[]))",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a not exists beside an outer expression comparison is a hash anti join": (
        "RP-1134",
        _ANALYSED,
        "explain select * from e where length(b) > 1"
        " and not exists (select 1 from e e2 where e2.a = e.a)",
        [
            "Hash Anti Join  (cost=27.50..48.75 rows=1 width=7)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "        Filter: (length(b) > 1)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on PostgreSQL 15.20: an IN list over an inner join's key
    # restricts that side's scan and leaves the join clause, as a bound
    # does; unpriced before RP-1134, which read it as an equality joining
    # the key's equivalence class.
    "an in list over an inner join's key restricts its scan": (
        "RP-1134",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where e.a in (1, 2, 3)",
        [
            "Hash Join  (cost=18.79..37.57 rows=3 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=18.75..18.75 rows=3 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..18.75 rows=3 width=7)",
            "              Filter: (a = ANY ('{1,2,3}'::integer[]))",
        ],
    ),
    # Measured on PostgreSQL 15.20: the LEFT join spelling of the anti
    # join beside an outer expression comparison (RP-1134).
    "a left join anti form beside an outer expression comparison": (
        "RP-1134",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a"
        " where length(e.b) > 1 and e2.a is null",
        [
            "Hash Anti Join  (cost=27.50..48.75 rows=1 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "        Filter: (length(b) > 1)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (a private cluster): an OR restricting
    # one side of an inner or LEFT join is that side's scan's Filter,
    # priced; a one-item IN list is an equality, which fixes the key's
    # class (found while working RP-1134).
    "an inner join beside an or restriction of one side": (
        "RP-1242",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where (e.b = 'v1' or e.b = 'v2')",
        [
            "Hash Join  (cost=22.38..43.02 rows=190 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=190 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=190 width=7)",
            "              Filter: ((b = 'v1'::text) OR (b = 'v2'::text))",
        ],
    ),
    "a left join beside an or restriction of its preserved key": (
        "RP-1242",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where (e.a > 900 or e.a < 10)",
        [
            "Hash Right Join  (cost=21.35..41.18 rows=108 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=108 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=108 width=7)",
            "              Filter: ((a > 900) OR (a < 10))",
        ],
    ),
    "a one item in list over an inner join's key fixes its class": (
        "RP-1242",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where e.a in (3)",
        [
            "Nested Loop  (cost=0.00..35.01 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on e e2  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: found while working
    # RP-1242.
    "an or restriction of the side with the key's index": (
        "RP-1242",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where (k.b = 'v1' or k.b = 'v2')",
        [
            "Hash Join  (cost=22.38..40.01 rows=190 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=190 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..20.00 rows=190 width=7)",
            "              Filter: ((b = 'v1'::text) OR (b = 'v2'::text))",
        ],
    ),
    "a self join with a fixed key beside an or restriction": (
        "RP-1242",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a"
        " where e.a = 3 and (e.b = 'v1' or e.b = 'v3')",
        [
            "Nested Loop  (cost=0.00..40.01 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=1 width=7)",
            "        Filter: ((a = 3) AND ((b = 'v1'::text) OR (b = 'v3'::text)))",
            "  ->  Seq Scan on e e2  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
        ],
    ),
    "a one item in list on the indexed side of a join fixes its class": (
        "RP-1242",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where k.a in (3)",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a one item in list is one operator a row": (
        "RP-1408",
        _ANALYSED,
        "explain select * from e where a in (3)",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "  Filter: (a = 3)",
        ],
    ),
    "a one item not in list is one operator a row": (
        "RP-1408",
        _ANALYSED,
        "explain select * from e where a not in (3)",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=999 width=7)",
            "  Filter: (a <> 3)",
        ],
    ),
    "a delete by a one item in list": (
        "RP-1408",
        _ANALYSED,
        "explain delete from e where a in (3)",
        [
            "Delete on e  (cost=0.00..17.50 rows=0 width=0)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=6)",
            "        Filter: (a = 3)",
        ],
    ),
    "a self join whose where fixes the key": (
        "RP-1409",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where e.a = 3",
        [
            "Nested Loop  (cost=0.00..35.01 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
            "  ->  Seq Scan on e e2  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 3)",
        ],
    ),
    "a self join on a primary key whose where fixes it": (
        "RP-1409",
        _ANALYSED,
        "explain select * from k join k k2 on k.a = k2.a where k.a = 3",
        [
            "Nested Loop  (cost=0.55..16.60 rows=1 width=14)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
            "  ->  Index Scan using k_pkey on k k2  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 3)",
        ],
    ),
    "a join whose where is a not equal on its key": (
        "RP-1410",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where e.a <> 3",
        [
            "Hash Join  (cost=27.50..47.63 rows=999 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=999 width=7)",
            "        Filter: (a <> 3)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join whose where is a not in list on its key": (
        "RP-1410",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where e.a not in (3, 4)",
        [
            "Hash Join  (cost=27.50..47.63 rows=998 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=998 width=7)",
            "        Filter: (a <> ALL ('{3,4}'::integer[]))",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a null test of the side with the key's index": (
        "RP-1411",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where k.b is null",
        [
            "Hash Join  (cost=15.01..32.65 rows=1 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1 width=7)",
            "              Filter: (b IS NULL)",
        ],
    ),
    "a like of the side with the key's index": (
        "RP-1411",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where k.b like 'v1%'",
        [
            "Hash Join  (cost=18.75..36.39 rows=100 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b ~~ 'v1%'::text)",
        ],
    ),
    "a scan implying a partial index's predicate": (
        "RP-1412",
        _PARTIAL_INDEX,
        "explain select * from p where b = 'v1'",
        [
            "Index Scan using p_part on p  (cost=0.14..13.64 rows=100 width=7)",
        ],
    ),
    "a join side implying a partial index's predicate": (
        "RP-1412",
        _PARTIAL_INDEX,
        "explain select * from e join p on e.a = p.a where p.b = 'v1'",
        [
            "Hash Join  (cost=14.89..34.64 rows=100 width=14)",
            "  Hash Cond: (e.a = p.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=13.64..13.64 rows=100 width=7)",
            "        ->  Index Scan using p_part on p  (cost=0.14..13.64 rows=100 width=7)",
        ],
    ),
    "a hash join side read through a bitmap or": (
        "RP-1413",
        _INDEXED_TEXT,
        "explain select * from e join i on e.a = i.a where (i.b = 'v1' or i.b = 'v2')",
        [
            "Hash Join  (cost=20.27..40.92 rows=190 width=14)",
            "  Hash Cond: (e.a = i.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.90..17.90 rows=190 width=7)",
            "        ->  Bitmap Heap Scan on i  (cost=9.90..17.90 rows=190 width=7)",
            "              Recheck Cond: ((b = 'v1'::text) OR (b = 'v2'::text))",
            "              ->  BitmapOr  (cost=9.90..9.90 rows=200 width=0)",
            "                    ->  Bitmap Index Scan on i_b  (cost=0.00..4.90 rows=100 width=0)",
            "                          Index Cond: (b = 'v1'::text)",
            "                    ->  Bitmap Index Scan on i_b  (cost=0.00..4.90 rows=100 width=0)",
            "                          Index Cond: (b = 'v2'::text)",
        ],
    ),
    "a left join beside an or strict in its nullable side is inner": (
        "RP-1414",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where (e2.b = 'v1' or e2.b = 'v2')",
        [
            "Hash Join  (cost=22.38..43.02 rows=190 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=190 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..20.00 rows=190 width=7)",
            "              Filter: ((b = 'v1'::text) OR (b = 'v2'::text))",
        ],
    ),
    "a scan filtered by a row comparison": (
        "RP-1415",
        _ANALYSED,
        "explain select * from e where (a, b) = (3, 'x')",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((a = 3) AND (b = 'x'::text))",
        ],
    ),
    "a scan filtered by a row in list of one": (
        "RP-1415",
        _ANALYSED,
        "explain select * from e where (a, b) in ((3, 'x'))",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "  Filter: ((a = 3) AND (b = 'x'::text))",
        ],
    ),
    "a scan filtered by a numeric equality": (
        "RP-1416",
        _SEVERAL_ARMS,
        "explain select * from m where c = 3",
        [
            "Seq Scan on m  (cost=0.00..19.50 rows=100 width=20)",
            "  Filter: (c = '3'::numeric)",
        ],
    ),
    "a scan filtered by a timestamp range": (
        "RP-1416",
        _SEVERAL_ARMS,
        "explain select * from m where d > '2020-01-05'",
        [
            "Seq Scan on m  (cost=0.00..19.50 rows=500 width=20)",
            "  Filter: (d > '2020-01-05 00:00:00'::timestamp without time zone)",
        ],
    ),
    "a scan filtered by a float8 range": (
        "RP-1416",
        _SEVERAL_ARMS,
        "explain select * from m where f > 3",
        [
            "Seq Scan on m  (cost=0.00..19.50 rows=600 width=20)",
            "  Filter: (f > '3'::double precision)",
        ],
    ),
    "a where repeating the on's equality": (
        "RP-1417",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where e.a = e2.a",
        [
            "Hash Join  (cost=27.50..56.25 rows=1000 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a one item in list repeating the on's equality": (
        "RP-1417",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where e.a in (e2.a)",
        [
            "Hash Join  (cost=27.50..56.25 rows=1000 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.20: a strict expression comparison over a
    # LEFT join's nullable side makes the join inner, pushed to that
    # side's scan (found while working RP-1134).
    "a left join beside a strict expression over its nullable side is inner": (
        "RP-1243",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where length(e2.b) > 1",
        [
            "Hash Join  (cost=24.16..46.24 rows=333 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..20.00 rows=333 width=7)",
            "              Filter: (length(b) > 1)",
        ],
    ),
    # Measured on PostgreSQL 15.20 (a private cluster): more strict
    # conjuncts that make an outer join inner, or a FULL join a RIGHT one.
    "a left join beside a like over its nullable side is inner": (
        "RP-1243",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e2.b like 'v1%'",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b ~~ 'v1%'::text)",
        ],
    ),
    "a left join beside an in list over its nullable side is inner": (
        "RP-1243",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e2.b in ('v1', 'v2')",
        [
            "Hash Join  (cost=20.00..40.75 rows=200 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=200 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=200 width=7)",
            "              Filter: (b = ANY ('{v1,v2}'::text[]))",
        ],
    ),
    "a left join beside a strict comparison over both sides is inner": (
        "RP-1243",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where length(e2.b) > e.a",
        [
            "Hash Join  (cost=27.50..61.25 rows=333 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  Join Filter: (length(e2.b) > e.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join beside a negated and over its nullable side is inner": (
        "RP-1243",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where not (e2.b = 'v1' and e2.a = 4)",
        [
            "Hash Join  (cost=27.50..61.25 rows=1000 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..20.00 rows=1000 width=7)",
            "        Filter: ((b <> 'v1'::text) OR (a <> 4))",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a right join beside a strict call over its nullable side is inner": (
        "RP-1243",
        _ANALYSED,
        "explain select * from e e2 right join e on e.a = e2.a where upper(e2.b) = 'V1'",
        [
            "Hash Join  (cost=20.06..38.86 rows=5 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=5 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..20.00 rows=5 width=7)",
            "              Filter: (upper(b) = 'V1'::text)",
        ],
    ),
    "a full join beside a strict call over one side is a right join": (
        "RP-1243",
        _ANALYSED,
        "explain select * from e full join e e2 on e.a = e2.a where length(e2.b) > 1",
        [
            "Hash Right Join  (cost=24.16..46.24 rows=333 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..20.00 rows=333 width=7)",
            "              Filter: (length(b) > 1)",
        ],
    ),
    "a left join beside an or over two nullable columns is inner": (
        "RP-1414",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where (e2.b = 'v1' or e2.a = 4)",
        [
            "Hash Join  (cost=21.26..41.02 rows=101 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=101 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..20.00 rows=101 width=7)",
            "              Filter: ((b = 'v1'::text) OR (a = 4))",
        ],
    ),
    # The reduced join is drawn as PostgreSQL's, its null test of the key
    # unpriced as an inner join's is.
    "a left join made inner beside a null test of its key is priced": (
        "RP-1364",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a"
        " where length(e2.b) > 1 and e2.a is null",
        [
            "Hash Join  (cost=20.01..38.77 rows=1 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=1 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..20.00 rows=1 width=7)",
            "              Filter: ((a IS NULL) AND (length(b) > 1))",
        ],
    ),
    # Measured on PostgreSQL 15.20: filters and a Join Filter that leave a
    # hash join unpriced (found while working RP-1243).
    "a hash join beside a between over an expression is priced": (
        "RP-1432",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where length(e2.b) between 1 and 3",
        [
            "Hash Join  (cost=25.06..43.86 rows=5 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=25.00..25.00 rows=5 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..25.00 rows=5 width=7)",
            "              Filter: ((length(b) >= 1) AND (length(b) <= 3))",
        ],
    ),
    "a hash join beside a not null test of an expression is priced": (
        "RP-1432",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where length(e2.b) is not null",
        [
            "Hash Join  (cost=27.50..58.68 rows=995 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..17.50 rows=995 width=7)",
            "        Filter: (length(b) IS NOT NULL)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a hash join beside a coalesce comparison is priced": (
        "RP-1432",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where coalesce(e2.b, 'zz') = 'zz'",
        [
            "Hash Join  (cost=17.56..36.36 rows=5 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=5 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=5 width=7)",
            "              Filter: (COALESCE(b, 'zz'::text) = 'zz'::text)",
        ],
    ),
    "a hash join beside an or of an expression is priced": (
        "RP-1432",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where (length(e2.b) > 1 or e2.a > 590)",
        [
            "Hash Join  (cost=30.09..54.91 rows=607 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=22.50..22.50 rows=607 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..22.50 rows=607 width=7)",
            "              Filter: ((length(b) > 1) OR (a > 590))",
        ],
    ),
    "a hash join beside a boolean test is priced": (
        "RP-1432",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where (e2.a > 4) is true",
        [
            "Hash Join  (cost=27.50..58.70 rows=996 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..17.50 rows=996 width=7)",
            "        Filter: ((a > 4) IS TRUE)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a hash join filtered by an or over both sides is priced": (
        "RP-1432",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where (e2.b = 'v1' or e.b = 'v2')",
        [
            "Hash Join  (cost=27.50..61.25 rows=190 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  Join Filter: ((e2.b = 'v1'::text) OR (e.b = 'v2'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19: a temporary table's scan names the
    # relation bare, as any other (found while working RP-981).
    "a scan of a temporary table names it bare": (
        "RP-1029",
        ["create temp table t (a int)"],
        "explain select * from t",
        ["Seq Scan on t  (cost=0.00..35.50 rows=2550 width=4)"],
    ),
    # A table of a schema on the search_path other than `public` is named
    # bare too (found while working RP-978).
    "a scan of a table in a schema on the search path names it bare": (
        "RP-1029",
        ["create schema q1", "set search_path = q1", "create table t (a int)"],
        "explain select * from t",
        ["Seq Scan on t  (cost=0.00..35.50 rows=2550 width=4)"],
    ),
    "a scan of an aliased temporary table names it and its alias": (
        "RP-1029",
        ["create temp table t (a int)"],
        "explain select * from t x",
        ["Seq Scan on t x  (cost=0.00..35.50 rows=2550 width=4)"],
    ),
    # Measured on PostgreSQL 15.19: an inner join on an expression key was
    # hashed on the expression (the mechanism RP-981 built on).
    "an inner join on an expression key is a hash join": (
        "RP-981",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a + 1",
        [
            "Hash Join  (cost=27.50..57.50 rows=1000 width=14)",
            "  Hash Cond: ((e2.a + 1) = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # ------------- RP-981 an anti join on an expression key
    # The ON strict in the nullable side's key through an expression was an
    # anti join too, hashed on the expression (found while working RP-908).
    "a left join on an expression key where the nullable side is null is a hash anti join": (
        "RP-981",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a + 1 where e2.a is null",
        [
            "Hash Anti Join  (cost=27.50..133.88 rows=500 width=14)",
            "  Hash Cond: (e.a = (e2.a + 1))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-1032, fixed): an expression key
    # against a unique column hashed the unique side, inner unique, once
    # the merge and the nested loop probing its index by the expression
    # were weighed beside it.
    "an expression key against a unique column is a hash join": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from e join k on k.a = e.a - 1",
        [
            "Hash Join  (cost=27.50..45.26 rows=1000 width=14)",
            "  Hash Cond: ((e.a - 1) = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1032, fixed):
    # the side its WHERE cuts to nine rows hashed, k probing it.
    "an expression key against a unique column, hashed as the smaller side": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from e join k on k.a = e.a - 1 where e.a < 10",
        [
            "Hash Join  (cost=17.61..37.70 rows=9 width=14)",
            "  Hash Cond: (k.a = (e.a - 1))",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=9 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=9 width=7)",
            "              Filter: (a < 10)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1032, fixed):
    # the unique side hashed, inner unique.
    "an expression key against a unique column in a left join is a hash left join": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from e left join k on k.a = e.a - 1",
        [
            "Hash Left Join  (cost=27.50..45.26 rows=1000 width=14)",
            "  Hash Cond: ((e.a - 1) = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1032, fixed):
    # the preserved unique side hashed.
    "an expression key against a preserved unique column is a hash right join": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from k left join e on k.a = e.a - 1",
        [
            "Hash Right Join  (cost=27.50..45.26 rows=1000 width=14)",
            "  Hash Cond: ((e.a - 1) = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1032, fixed):
    # `int84eq` hashes in the integer family, the cast `int48` one operator a row.
    "a cast key against another integer type is a hash join": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from e join e e2 on e.a::bigint = e2.a",
        [
            "Hash Join  (cost=27.50..57.50 rows=1000 width=14)",
            "  Hash Cond: ((e.a)::bigint = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1032, fixed):
    # `int24eq`, the cast `int42` one operator, k inner unique.
    "a cast key against a unique column of another integer type is a hash join": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from e join k on e.a::smallint = k.a",
        [
            "Hash Join  (cost=27.50..45.26 rows=1000 width=14)",
            "  Hash Cond: ((e.a)::smallint = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1032, fixed):
    # the expression's Sort Key its projected value.
    "an expression key in a left join the merge wins is a merge left join": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Left Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1127, found while
    # working RP-1032): the WHERE's equality is the join clause its ON form is.
    "an expression equality in a comma join's where is a merge join": (
        "RP-1127",
        _ANALYSED,
        "explain select * from e, e e2 where e.b = e2.b || 'x'",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1127, found while
    # working RP-1032): the semi join made inner over the unique side, hashed.
    "an in of an outer expression over a unique column is a hash join": (
        "RP-1127",
        _ANALYSED,
        "explain select * from e where a + 1 in (select a from k)",
        [
            "Hash Join  (cost=27.50..45.26 rows=1000 width=7)",
            "  Hash Cond: ((e.a + 1) = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1129, found while
    # working RP-1032): `cost_agg`'s AGG_PLAIN over the hash join, each scan
    # narrowed to its key. Printed zero costs until RP-1129 priced the join
    # under the Aggregate as the select of the rows it aggregates.
    "an aggregate over a hash join is priced": (
        "RP-1129",
        _ANALYSED,
        "explain select count(*) from e join k on k.a = e.a",
        [
            "Aggregate  (cost=47.64..47.65 rows=1 width=8)",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=0)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1129, found while
    # working RP-1032): as over a column key, the clause paying the
    # expression's operator. Drawn as an unpriced Nested Loop until RP-1129.
    "an aggregate over a hash join on an expression key is priced": (
        "RP-1129",
        _ANALYSED,
        "explain select count(*) from e join k on k.a = e.a - 1",
        [
            "Aggregate  (cost=47.76..47.77 rows=1 width=8)",
            "  ->  Hash Join  (cost=27.50..45.26 rows=1000 width=0)",
            "        Hash Cond: ((e.a - 1) = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1130, fixed;
    # found while working RP-1032): the filter was over the join, its
    # rows the one a NULL test left, its NullTest costing nothing.
    "a left join filtered on its nullable side's other column is priced": (
        "RP-1130:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e2.b is null",
        [
            "Hash Left Join  (cost=27.50..56.25 rows=1 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  Filter: (e2.b IS NULL)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1130, fixed;
    # found while working RP-1032): the nullable side's expression key
    # was a Hash Right Join hashing the preserved side.
    "a left join on an expression key filtered on its nullable side's other column is priced": (
        "RP-1130:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a + 1 where e2.b is null",
        [
            "Hash Right Join  (cost=27.50..57.50 rows=1 width=14)",
            "  Hash Cond: ((e2.a + 1) = e.a)",
            "  Filter: (e2.b IS NULL)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1130, fixed):
    # beside the NULL test, a restriction of the preserved side was pushed
    # to its scan, which PostgreSQL then hashed.
    "a left join filtered on its nullable side and restricted on its preserved side is priced": (
        "RP-1130:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e2.b is null and e.b = 'v1'",
        [
            "Hash Right Join  (cost=18.75..38.50 rows=1 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  Filter: (e2.b IS NULL)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1130, fixed): the
    # filter's rows were the column's measured null fraction of the
    # join's, here a quarter.
    "a left join filtered on a nullable column holding nulls is priced": (
        "RP-1130:fixed",
        _ANALYSED_NULLS,
        "explain select * from e left join n on e.a = n.a where n.b is null",
        [
            "Hash Left Join  (cost=27.50..56.25 rows=250 width=13)",
            "  Hash Cond: (e.a = n.a)",
            "  Filter: (n.b IS NULL)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=6)",
            "        ->  Seq Scan on n  (cost=0.00..15.00 rows=1000 width=6)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1237, found while
    # working RP-1130): an ON strict in the nullable column the WHERE tests
    # IS NULL makes the join an anti join. Here it was an unpriced Hash
    # Left Join filtered on the test: only a test of the join key itself
    # was taken as one.
    "a left join whose on restricts the nullable column its where tests is an anti join": (
        "RP-1237:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a and e2.b = 'v1' where e2.b is null",
        [
            "Hash Anti Join  (cost=18.75..45.49 rows=900 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a left join whose join filter reads the nullable column its where tests is an anti join": (
        "RP-1237:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a and e.b < e2.b where e2.b is null",
        [
            "Hash Anti Join  (cost=27.50..53.84 rows=667 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  Join Filter: (e.b < e2.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1237): the same,
    # the ON strict in the tested column through an IS NOT NULL
    # (`find_nonnullable_vars` takes one), a `<>` join filter (whose
    # `neqjoinsel` at JOIN_ANTI is its left operand's non-NULL share), and
    # a `<` with no hash clause beside it, a nested loop. A column only the
    # absorbed IS NULL reads is carried by no scan, and a second test
    # beside it goes with it.
    "a left join whose on tests the nullable column is not null is an anti join": (
        "RP-1237:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a and e2.b is not null"
        " where e2.b is null",
        [
            "Hash Anti Join  (cost=27.50..46.25 rows=1 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "              Filter: (b IS NOT NULL)",
        ],
    ),
    "a left join whose <> join filter reads the nullable column its where tests is an anti join": (
        "RP-1237:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a and e.b <> e2.b where e2.b is null",
        [
            "Hash Anti Join  (cost=27.50..46.25 rows=1 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  Join Filter: (e.b <> e2.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join on an inequality alone reading its tested column is an anti join": (
        "RP-1237:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.b < e2.b where e2.b is null",
        [
            "Nested Loop Anti Join  (cost=0.00..10047.48 rows=667 width=14)",
            "  Join Filter: (e.b < e2.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an anti join carries no column only its absorbed is null reads": (
        "RP-1237:fixed",
        _ANALYSED,
        "explain select e.a from e left join e e2 on e.a = e2.a and e2.b = 'v1' where e2.b is null",
        [
            "Hash Anti Join  (cost=18.75..45.49 rows=900 width=4)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=100 width=4)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a left join whose where tests two nullable columns is null is an anti join": (
        "RP-1237:fixed",
        _ANALYSED,
        "explain select e.a from e left join e e2 on e.a = e2.a"
        " where e2.a is null and e2.b is null",
        [
            "Hash Anti Join  (cost=27.50..46.25 rows=1 width=4)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1237): on two
    # hash clauses the anti join's selectivity is both clauses'
    # `eqjoinsel_semi`, and each is paid a built and a probed row.
    "a left join on two hash clauses whose where tests one is null is an anti join": (
        "RP-1237",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a and e.b = e2.b where e2.b is null",
        [
            "Hash Anti Join  (cost=30.00..52.50 rows=1 width=14)",
            "  Hash Cond: ((e.a = e2.a) AND (e.b = e2.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1358, found
    # while working RP-1237): a subquery's or a view's own WHERE is no
    # ON qual, so it leaves the join a LEFT join, the IS NULL its Filter
    # and the nullable side's scan filtered by that WHERE.
    "a left join to a filtered subquery tested is null on that column is priced": (
        "RP-1358",
        _ANALYSED,
        "explain select * from e left join (select * from e where b = 'v1') e2 on e.a = e2.a"
        " where e2.b is null",
        [
            "Hash Left Join  (cost=18.75..38.50 rows=1 width=14)",
            "  Hash Cond: (e.a = e_1.a)",
            "  Filter: (e_1.b IS NULL)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e e_1  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a left join to a filtered view tested is null on that column is priced": (
        "RP-1358",
        _ANALYSED + ["create view ev as select * from e where b = 'v1'"],
        "explain select * from e left join ev e2 on e.a = e2.a where e2.b is null",
        [
            "Hash Left Join  (cost=18.75..38.50 rows=1 width=14)",
            "  Hash Cond: (e.a = e_1.a)",
            "  Filter: (e_1.b IS NULL)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e e_1  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1238, fixed;
    # found while working RP-1130): the preserved side's own NULL test was
    # its scan's filter, one row, which PostgreSQL hashed.
    "a left join whose where tests its preserved side is null is priced": (
        "RP-1238",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e.b is null",
        [
            "Hash Right Join  (cost=15.01..33.77 rows=1 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1 width=7)",
            "              Filter: (b IS NULL)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1238, fixed): any
    # restriction of the preserved side alone was its scan's, below the
    # join it left outer.
    "a left join whose where restricts its preserved side is priced": (
        "RP-1238",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e.b = 'v1'",
        [
            "Hash Right Join  (cost=18.75..38.50 rows=100 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a left join whose where tests its preserved side is not null is priced": (
        "RP-1238",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e.b is not null",
        [
            "Hash Left Join  (cost=27.50..56.25 rows=1000 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Filter: (b IS NOT NULL)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join with a join filter whose where tests its preserved side is null is priced": (
        "RP-1238",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a and e.b < e2.b where e.b is null",
        [
            "Hash Right Join  (cost=15.01..33.77 rows=1 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  Join Filter: (e.b < e2.b)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1 width=7)",
            "              Filter: (b IS NULL)",
        ],
    ),
    "a left join on an expression key whose where tests its preserved side is null is priced": (
        "RP-1238",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a + 1 where e.b is null",
        [
            "Hash Right Join  (cost=15.01..35.02 rows=1 width=14)",
            "  Hash Cond: ((e2.a + 1) = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1 width=7)",
            "              Filter: (b IS NULL)",
        ],
    ),
    # Beside the test, an expression comparison of the preserved side was
    # pushed to its scan too (RP-423).
    "a left join whose where tests its preserved side is null beside an expression is priced": (
        "RP-1238",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a"
        " where e.b is null and length(e.b) > 1",
        [
            "Hash Right Join  (cost=20.01..38.77 rows=1 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=20.00..20.00 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=1 width=7)",
            "              Filter: ((b IS NULL) AND (length(b) > 1))",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1364, found
    # while working RP-1238): a side's NULL test of its own join key is its
    # scan's filter, one row, which PostgreSQL hashes.
    "an inner join whose where tests one side's key is null is priced": (
        "RP-1364",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where e.a is null",
        [
            "Hash Join  (cost=15.01..33.77 rows=1 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1 width=7)",
            "              Filter: (a IS NULL)",
        ],
    ),
    "a left join whose where tests its preserved key is null is priced": (
        "RP-1364",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a where e.a is null",
        [
            "Hash Right Join  (cost=15.01..33.77 rows=1 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1 width=7)",
            "              Filter: (a IS NULL)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1317, found while
    # working RP-1238): the preserved side's NULL test cut it to one row,
    # which probes the nullable side's primary key.
    "a left join's preserved side cut to one row by a null test probes the nullable index": (
        "RP-1317:fixed",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a where e.b is null",
        [
            "Nested Loop Left Join  (cost=0.28..23.31 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1 width=7)",
            "        Filter: (b IS NULL)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-1032, fixed): a text expression key
    # over a column of ten values merged, the expression's Sort Key its
    # projected value.
    "an expression key over a column of few values is a merge join": (
        "RP-1032:fixed",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19 (RP-1071, found while working RP-1032): VERBOSE
    # of a merge join lists each node's Output, the expression's Sort
    # carrying the projected value.
    "verbose of a merge join on an expression key": (
        "RP-1071",
        _ANALYSED,
        "explain verbose select * from e join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Output: e.a, e.b, e2.a, e2.b",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e.a, e.b",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Output: e2.a, e2.b, ((e2.b || 'x'::text))",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on public.e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e2.a, e2.b, (e2.b || 'x'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1071): a narrower
    # select list leaves the expression side's Sort the join's column and
    # its key, and a WHERE on the column side prints as that scan's Filter.
    "verbose of a merge join on an expression key returning one column": (
        "RP-1071",
        _ANALYSED,
        "explain verbose select e.a from e join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=4)",
            "  Output: e.a",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e.a, e.b",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=3)",
            "        Output: e2.b, ((e2.b || 'x'::text))",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on public.e e2  (cost=0.00..15.00 rows=1000 width=3)",
            "              Output: e2.b, (e2.b || 'x'::text)",
        ],
    ),
    "verbose of a merge join on an expression key with a where": (
        "RP-1071",
        _ANALYSED,
        "explain verbose select * from e join e e2 on e.b = e2.b || 'x' where e.a > 5",
        [
            "Merge Join  (cost=131.87..226.40 rows=4975 width=14)",
            "  Output: e.a, e.b, e2.a, e2.b",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=67.04..69.53 rows=995 width=7)",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e  (cost=0.00..17.50 rows=995 width=7)",
            "              Output: e.a, e.b",
            "              Filter: (e.a > 5)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Output: e2.a, e2.b, ((e2.b || 'x'::text))",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on public.e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e2.a, e2.b, (e2.b || 'x'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: a join on an
    # expression of each side, and one ordered by its merge key, are both
    # the priced Merge Join, the latter with no Sort above it.
    # Measured on PostgreSQL 15.20 (RP-1131, fixed): an expression on each
    # side of the one clause sorts both inputs on its expression, each
    # with no statistics, and the merge was priced beside the hash join.
    "a join on an expression of each side is a merge join": (
        "RP-1131:fixed",
        _ANALYSED,
        "explain select * from e join e e2 on e.b || 'y' = e2.b || 'x'",
        [
            "Merge Join  (cost=129.66..239.66 rows=5000 width=14)",
            "  Merge Cond: (((e.b || 'y'::text)) = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.b || 'y'::text))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The cheapest path, the merge, already in the ORDER BY's order
    # (`create_ordered_paths`): no Sort above it (RP-1131, fixed).
    "a join on an expression key ordered by its merge key is a merge join": (
        "RP-1131:fixed",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b || 'x' order by e.b",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1131, fixed):
    # integer expressions on each side, a LEFT join, an ORDER BY in the
    # other direction (the merge's pathkeys adopt it), and one the merge
    # does not yield (a Sort over it).
    "a join on an integer expression of each side is a merge join": (
        "RP-1131:fixed",
        _ANALYSED,
        "explain select * from e join e e2 on e.a + 1 = e2.a + 2",
        [
            "Merge Join  (cost=129.66..239.66 rows=5000 width=14)",
            "  Merge Cond: (((e.a + 1)) = ((e2.a + 2)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.a + 1))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.a + 2))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join on an expression of each side is a merge left join": (
        "RP-1131:fixed",
        _ANALYSED,
        "explain select * from e left join e e2 on e.b || 'y' = e2.b || 'x'",
        [
            "Merge Left Join  (cost=129.66..239.66 rows=5000 width=14)",
            "  Merge Cond: (((e.b || 'y'::text)) = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.b || 'y'::text))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on an expression key ordered by its merge key descending": (
        "RP-1131:fixed",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b || 'x' order by e.b desc",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b DESC",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text)) DESC",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on an expression key ordered by another column sorts its merge": (
        "RP-1131:fixed",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b || 'x' order by e2.a",
        [
            "Sort  (cost=531.85..544.35 rows=5000 width=14)",
            "  Sort Key: e2.a",
            "  ->  Merge Join  (cost=129.66..224.66 rows=5000 width=14)",
            "        Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "        ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "              Sort Key: e.b",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "              Sort Key: ((e2.b || 'x'::text))",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1131, fixed by RP-1239): a merge on several clauses, one an
    # expression of each side, sorted on every key.
    "a join on an expression of each side beside a column pair is a merge join": (
        "RP-1239",
        _ANALYSED,
        "explain select * from e join e e2 on e.a + 1 = e2.a + 2 and e.b = e2.b",
        [
            "Merge Join  (cost=129.66..159.66 rows=500 width=14)",
            "  Merge Cond: ((((e.a + 1)) = ((e2.a + 2))) AND (e.b = e2.b))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.a + 1)), e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.a + 2)), e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on two expression pairs is a merge join": (
        "RP-1239",
        _ANALYSED,
        "explain select * from e join e e2 on e.a + 1 = e2.a + 2 and e.b || 'y' = e2.b || 'x'",
        [
            "Merge Join  (cost=129.66..164.91 rows=25 width=14)",
            "  Merge Cond: ((((e.a + 1)) = ((e2.a + 2))) AND"
            " (((e.b || 'y'::text)) = ((e2.b || 'x'::text))))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.a + 1)), ((e.b || 'y'::text))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.a + 2)), ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1239): an ORDER BY a bare column of the second clause leads the
    # merge with that clause (`select_outer_pathkeys_for_merge` adopts the
    # query's pathkeys), so no Sort is drawn over the join.
    "a join on an expression pair and a column pair ordered by the column": (
        "RP-1367",
        _ANALYSED,
        "explain select * from e join e e2 on e.a + 1 = e2.a + 2 and e.b = e2.b order by e.b",
        [
            "Merge Join  (cost=129.66..159.66 rows=500 width=14)",
            "  Merge Cond: ((e.b = e2.b) AND (((e.a + 1)) = ((e2.a + 2))))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b, ((e.a + 1))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e2.b, ((e2.a + 2))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1239): a merge on several clauses with an ON inequality its join
    # filter.
    "a join on an expression pair and a column pair beside an inequality is a merge join": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e join e e2 on e.a + 1 = e2.a + 2 and e.b = e2.b and e.a < e2.a",
        [
            "Merge Join  (cost=129.66..160.91 rows=167 width=14)",
            "  Merge Cond: ((((e.a + 1)) = ((e2.a + 2))) AND (e.b = e2.b))",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.a + 1)), e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.a + 2)), e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1131): the inequality the merge's join filter.
    "a join on an expression key beside an inequality is a merge join": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b || 'x' and e.a < e2.a",
        [
            "Merge Join  (cost=129.66..237.16 rows=1667 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1131, fixed by RP-1241): a cast whose operand is an expression,
    # hashed.
    "a join on a cast of an expression is a hash join": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e join e e2 on (e.a + 1)::bigint = e2.a",
        [
            "Hash Join  (cost=27.50..58.75 rows=1000 width=14)",
            "  Hash Cond: (((e.a + 1))::bigint = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1241, fixed): the
    # cast's operand an expression on either side, an I/O conversion, a cast
    # within a cast's operand, and a coercion the operand's operator adds
    # (`(e.a)::numeric + 1.5`), each charged.
    "a left join on a cast of an expression is a hash left join": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e left join e e2 on e2.a = (e.a + 1)::bigint",
        [
            "Hash Left Join  (cost=27.50..58.75 rows=1000 width=14)",
            "  Hash Cond: (((e.a + 1))::bigint = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a cast of an expression to text is a merge join": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e join e e2 on (e.a + 1)::text = e2.b",
        [
            "Merge Join  (cost=129.66..254.66 rows=5000 width=14)",
            "  Merge Cond: ((((e.a + 1))::text) = e2.b)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: (((e.a + 1))::text)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a cast of an expression of each side is a merge join": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e join e e2 on (e.a + 1)::bigint = (e2.a + 2)::bigint",
        [
            "Merge Join  (cost=129.66..269.66 rows=5000 width=14)",
            "  Merge Cond: ((((e.a + 1))::bigint) = (((e2.a + 2))::bigint))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: (((e.a + 1))::bigint)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: (((e2.a + 2))::bigint)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a cast within a cast's operand is a hash join": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e join e e2 on ((e.a + 1)::bigint + 1)::int = e2.a",
        [
            "Hash Join  (cost=27.50..61.25 rows=1000 width=14)",
            "  Hash Cond: (((((e.a + 1))::bigint + 1))::integer = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a cast of an expression its operator coerces is a hash join": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e join e e2 on (e.a * 1.5 + e.a)::int = e2.a",
        [
            "Hash Join  (cost=27.50..62.50 rows=1000 width=14)",
            "  Hash Cond: (((((e.a)::numeric * 1.5) + (e.a)::numeric))::integer = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a cast of an expression beside an inequality is a merge join": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e join e e2 on (e.a + 1)::text = e2.b and e.a < e2.a",
        [
            "Merge Join  (cost=129.66..267.16 rows=1667 width=14)",
            "  Merge Cond: ((((e.a + 1))::text) = e2.b)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: (((e.a + 1))::text)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join filter over a cast of an expression is priced": (
        "RP-1241",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b and (e.a + 1)::bigint < e2.a",
        [
            "Hash Join  (cost=27.50..1920.00 rows=33333 width=14)",
            "  Hash Cond: (e.b = e2.b)",
            "  Join Filter: (((e.a + 1))::bigint < e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): a join filter's operators coerce both columns to numeric, each
    # a function call a pair.
    "a join inequality its operators coerce is charged the coercions": (
        "RP-1386",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b and e.a + 1.5 < e2.a",
        [
            "Hash Join  (cost=27.50..2170.00 rows=33333 width=14)",
            "  Hash Cond: (e.b = e2.b)",
            "  Join Filter: (((e.a)::numeric + 1.5) < (e2.a)::numeric)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join not-equal its operands' operators coerce is charged the coercions": (
        "RP-1386",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b and e.a + 1.5 <> e2.a",
        [
            "Hash Join  (cost=27.50..2170.00 rows=99500 width=14)",
            "  Hash Cond: (e.b = e2.b)",
            "  Join Filter: (((e.a)::numeric + 1.5) <> (e2.a)::numeric)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): a cast to the operand's own type is no node, a binary
    # coercible one a RelabelType that costs nothing.
    "a join on a cast of a column to its own type is a hash join": (
        "RP-1387",
        _ANALYSED,
        "explain select * from e join e e2 on e.a::int = e2.a",
        [
            "Hash Join  (cost=27.50..56.25 rows=1000 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a cast of an expression to its own type is a hash join": (
        "RP-1387",
        _ANALYSED,
        "explain select * from e join e e2 on (e.a + 1)::int = e2.a",
        [
            "Hash Join  (cost=27.50..57.50 rows=1000 width=14)",
            "  Hash Cond: ((e.a + 1) = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a binary coercible cast of an expression is a merge join": (
        "RP-1387",
        _ANALYSED,
        "explain select * from e join e e2 on (e.b || 'x')::varchar = e2.b",
        [
            "Merge Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Merge Cond: (((e.b || 'x'::text)) = e2.b)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.b || 'x'::text))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): two hash clauses, one between two integer types.
    "a join on a cast key beside a column pair is a hash join": (
        "RP-1388",
        _ANALYSED,
        "explain select * from e join e e2 on e.a::bigint = e2.a and e.b = e2.b",
        [
            "Hash Join  (cost=30.00..54.75 rows=100 width=14)",
            "  Hash Cond: (((e.a)::bigint = e2.a) AND (e.b = e2.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): the anti join's cheapest path a merge on the expression.
    "an anti join on a costlier expression key is a merge anti join": (
        "RP-1389",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a = e2.a + 1 + 1 where e2.a is null",
        [
            "Merge Anti Join  (cost=129.66..159.66 rows=500 width=14)",
            "  Merge Cond: (e.a = (((e2.a + 1) + 1)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.a",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: (((e2.a + 1) + 1))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): `int4 || unknown` is `textanycat`'s `anynonarray || text`,
    # inlined to `(a)::text || 'x'::text`.
    "a join on an integer concatenated with a literal prints its condition": (
        "RP-1390",
        _ANALYSED,
        "explain select * from e join e e2 on e.a || 'x' = e2.b",
        [
            "Merge Join  (cost=129.66..254.66 rows=5000 width=14)",
            "  Merge Cond: ((((e.a)::text || 'x'::text)) = e2.b)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: (((e.a)::text || 'x'::text))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a filter on an integer concatenated with a literal is printed": (
        "RP-1390",
        _ANALYSED,
        "explain select * from e where a || 'x' = b",
        [
            "Seq Scan on e  (cost=0.00..25.00 rows=5 width=7)",
            "  Filter: (((a)::text || 'x'::text) = b)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): `eval_const_expressions` folds `2 * 3` before the plan.
    "a join key's constant operand is folded": (
        "RP-1391",
        _ANALYSED,
        "explain select * from e join e e2 on e.a + 2 * 3 = e2.a",
        [
            "Hash Join  (cost=27.50..57.50 rows=1000 width=14)",
            "  Hash Cond: ((e.a + 6) = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join filter's constant operand is folded": (
        "RP-1391",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b and e.a + 2 * 3 < e2.a",
        [
            "Hash Join  (cost=27.50..1670.00 rows=33333 width=14)",
            "  Hash Cond: (e.b = e2.b)",
            "  Join Filter: ((e.a + 6) < e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a filter's constant operand is folded": (
        "RP-1391",
        _ANALYSED,
        "explain select * from e where a + 2 * 3 = 10",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=5 width=7)",
            "  Filter: ((a + 6) = 10)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): the comparison is numeric's, `(k.a)::numeric`, which no index
    # on `k.a` serves.
    "a join inequality that coerces an indexed key does not probe its index": (
        "RP-1392",
        _ANALYSED,
        "explain select * from e join k on e.a + 1.5 < k.a",
        [
            "Nested Loop  (cost=0.00..22532.50 rows=333333 width=14)",
            "  Join Filter: (((e.a)::numeric + 1.5) < (k.a)::numeric)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1241): a call, a COALESCE and a CASE as a join key.
    "a join on a call is a hash join": (
        "RP-1393",
        _ANALYSED,
        "explain select * from e join e e2 on length(e.b) = e2.a",
        [
            "Hash Join  (cost=27.50..57.50 rows=1000 width=14)",
            "  Hash Cond: (length(e.b) = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a cast of a call is a hash join": (
        "RP-1393",
        _ANALYSED,
        "explain select * from e join e e2 on length(e.b)::bigint = e2.a",
        [
            "Hash Join  (cost=27.50..58.75 rows=1000 width=14)",
            "  Hash Cond: ((length(e.b))::bigint = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a coalesce is a hash join": (
        "RP-1393",
        _ANALYSED,
        "explain select * from e join e e2 on coalesce(e.a, 1) = e2.a",
        [
            "Hash Join  (cost=27.50..56.25 rows=1000 width=14)",
            "  Hash Cond: (COALESCE(e.a, 1) = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19: ANALYZE of an anti join hashed on an
    # expression counted its children and its hash table, as one hashed on
    # a column did; both printed only the join's own rows here before
    # RP-1033.
    "analyze of an anti join on an expression key": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e left join e e2 on e.a = e2.a + 1 where e2.a is null",
        [
            "Hash Anti Join (actual rows=1 loops=1)",
            "  Hash Cond: (e.a = (e2.a + 1))",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on PostgreSQL 15.19: a column-key anti join's counts (RP-1033).
    "analyze of an anti join on a column key": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e left join e e2 on e.a = e2.a where e2.a is null",
        [
            "Hash Anti Join (actual rows=0 loops=1)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on PostgreSQL 15.19: an inner join hashed on a column against
    # the other side's expression, probed by the expression (RP-1033).
    "analyze of an inner join on an expression key": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e join e e2 on e.a = e2.a + 1",
        [
            "Hash Join (actual rows=999 loops=1)",
            "  Hash Cond: ((e2.a + 1) = e.a)",
            "  ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on PostgreSQL 15.19: the hashed side's tuples are the
    # columns the join returns, one here (RP-1033).
    "analyze of an expression key join returning one column": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select e.a from e join e e2 on e.a = e2.a * 2",
        [
            "Hash Join (actual rows=500 loops=1)",
            "  Hash Cond: ((e2.a * 2) = e.a)",
            "  ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 44kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on PostgreSQL 15.19: a LEFT join on an expression key hashes
    # its preserved side, a Hash Right Join (RP-1033).
    "analyze of a left join on an expression key": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e left join e e2 on e.a = e2.a + 1",
        [
            "Hash Right Join (actual rows=1000 loops=1)",
            "  Hash Cond: ((e2.a + 1) = e.a)",
            "  ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on PostgreSQL 15.19: a Merge Join on an expression key counts
    # its Sorts, each Sort's method and memory, and its scans; the inner
    # Sort returns the 901 rows the merge read before the outer side ran out.
    "analyze of a merge join on an expression key": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Join (actual rows=0 loops=1)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort (actual rows=1000 loops=1)",
            "        Sort Key: e.b",
            "        Sort Method: quicksort  Memory: 71kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Sort (actual rows=901 loops=1)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        Sort Method: quicksort  Memory: 79kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: the inner Sort counts
    # each row the merge re-read after restoring its mark, 99,901 for the
    # 100 groups of 1,000 (RP-1033).
    "analyze of a merge join re-reads each inner group": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e join e e2 on e.b || '' = e2.b",
        [
            "Merge Join (actual rows=100000 loops=1)",
            "  Merge Cond: (((e.b || ''::text)) = e2.b)",
            "  ->  Sort (actual rows=1000 loops=1)",
            "        Sort Key: ((e.b || ''::text))",
            "        Sort Method: quicksort  Memory: 79kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Sort (actual rows=99901 loops=1)",
            "        Sort Key: e2.b",
            "        Sort Method: quicksort  Memory: 71kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: a filtered side sorts
    # the rows its Filter keeps, and the key expression's side holds the
    # column it reads beside the value it computes (RP-1033).
    "analyze of a merge join over a filtered scan": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e join e e2 on e.b = e2.b || 'xxxxxxxxxxxxxxxxxxxxx'"
        " where e.a < 500",
        [
            "Merge Join (actual rows=0 loops=1)",
            "  Merge Cond: (e.b = ((e2.b || 'xxxxxxxxxxxxxxxxxxxxx'::text)))",
            "  ->  Sort (actual rows=499 loops=1)",
            "        Sort Key: e.b",
            "        Sort Method: quicksort  Memory: 48kB",
            "        ->  Seq Scan on e (actual rows=499 loops=1)",
            "              Filter: (a < 500)",
            "              Rows Removed by Filter: 501",
            "  ->  Sort (actual rows=901 loops=1)",
            "        Sort Key: ((e2.b || 'xxxxxxxxxxxxxxxxxxxxx'::text))",
            "        Sort Method: quicksort  Memory: 95kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: a Merge Left Join
    # (RP-1033).
    "analyze of a merge left join on an expression key": (
        "RP-1033:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e left join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Left Join (actual rows=1000 loops=1)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort (actual rows=1000 loops=1)",
            "        Sort Key: e.b",
            "        Sort Method: quicksort  Memory: 71kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Sort (actual rows=901 loops=1)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        Sort Method: quicksort  Memory: 79kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: the outer side's
    # first NULL key ends an inner merge join, so its Sort returns only the
    # 259 rows before it (`MJEvalOuterValues`, RP-1033).
    "analyze of a merge join stops at a null key": (
        "RP-1033:fixed",
        _ANALYSED
        + [
            "create table n (a int, b text)",
            "insert into n select g, case when g % 7 = 0 then null"
            " else 'v' || (g % 5) end from generate_series(1, 300) g",
            "analyze n",
        ],
        "explain (analyze, costs off, timing off, summary off)"
        " select n.a from n join e on n.b = e.b || ''",
        [
            "Merge Join (actual rows=25800 loops=1)",
            "  Merge Cond: (n.b = ((e.b || ''::text)))",
            "  ->  Sort (actual rows=259 loops=1)",
            "        Sort Key: n.b",
            "        Sort Method: quicksort  Memory: 39kB",
            "        ->  Seq Scan on n (actual rows=300 loops=1)",
            "  ->  Sort (actual rows=25801 loops=1)",
            "        Sort Key: ((e.b || ''::text))",
            "        Sort Method: quicksort  Memory: 71kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: a Sort's ANALYZE
    # prints its method and memory and counts its scan (found while
    # working RP-1033).
    "analyze of a sort prints its method and counts its scan": (
        "RP-1296:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select * from e order by b",
        [
            "Sort (actual rows=1000 loops=1)",
            "  Sort Key: b",
            "  Sort Method: quicksort  Memory: 71kB",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (RP-1296): a Sort's
    # Filter removals; under a LIMIT a bounded heap, whose build keeps the
    # tuples it displaces counted (`make_bounded_heap`), and a sort the
    # bound never reaches, quicksorted in an aset.c context; under WITH
    # TIES no bound, and one row more fetched.
    "analyze of a sort counts its scan's filter": (
        "RP-1296:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e where a > 500 order by b",
        [
            "Sort (actual rows=500 loops=1)",
            "  Sort Key: b",
            "  Sort Method: quicksort  Memory: 48kB",
            "  ->  Seq Scan on e (actual rows=500 loops=1)",
            "        Filter: (a > 500)",
            "        Rows Removed by Filter: 500",
        ],
    ),
    "analyze of a sort under a limit is a top-n heapsort": (
        "RP-1296:fixed",
        _WIDE,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from w order by b limit 5 offset 10",
        [
            "Limit (actual rows=5 loops=1)",
            "  ->  Sort (actual rows=15 loops=1)",
            "        Sort Key: b",
            "        Sort Method: top-N heapsort  Memory: 28kB",
            "        ->  Seq Scan on w (actual rows=1000 loops=1)",
        ],
    ),
    "analyze of a sort its limit never bounds": (
        "RP-1296:fixed",
        _WIDE,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from w order by b limit 600",
        [
            "Limit (actual rows=600 loops=1)",
            "  ->  Sort (actual rows=600 loops=1)",
            "        Sort Key: b",
            "        Sort Method: quicksort  Memory: 165kB",
            "        ->  Seq Scan on w (actual rows=1000 loops=1)",
        ],
    ),
    "analyze of a sort under with ties": (
        "RP-1296:fixed",
        _WIDE,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from w order by a fetch first 3 rows with ties",
        [
            "Limit (actual rows=3 loops=1)",
            "  ->  Sort (actual rows=4 loops=1)",
            "        Sort Key: a",
            "        Sort Method: quicksort  Memory: 133kB",
            "        ->  Seq Scan on w (actual rows=1000 loops=1)",
        ],
    ),
    # Still open: an ORDER BY expression, computed into the scan's target
    # list (RP-1296).
    "analyze of a sort on an expression key": (
        "RP-1296",
        _WIDE,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from w order by a % 7 limit 3",
        [
            "Limit (actual rows=3 loops=1)",
            "  ->  Sort (actual rows=3 loops=1)",
            "        Sort Key: ((a % 7))",
            "        Sort Method: top-N heapsort  Memory: 25kB",
            "        ->  Seq Scan on w (actual rows=1000 loops=1)",
        ],
    ),
    # ------------- RP-1297 a FULL join on an expression key
    # Measured on a private PostgreSQL 15.20 cluster: a FULL join on an
    # expression key is a merge join (found while working RP-1033). It was
    # an unpriced Nested Loop Full Join with the ON its Join Filter.
    "a full join on an expression key is a merge join": (
        "RP-1297",
        _ANALYSED,
        "explain (costs off) select * from e full join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Full Join",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e",
            "  ->  Sort",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: the merge priced,
    # `add_paths_to_joinrel` weighing it against each side hashed.
    "a full join on an expression key is priced": (
        "RP-1297",
        _ANALYSED,
        "explain select * from e full join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Full Join  (cost=129.66..224.66 rows=5000 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: hashing the column's
    # side, the expression's outer.
    "a full join on an expression key is a hash full join": (
        "RP-1297",
        _ANALYSED,
        "explain select * from e full join e e2 on e.a = e2.a + 1",
        [
            "Hash Full Join  (cost=27.50..57.50 rows=1000 width=14)",
            "  Hash Cond: ((e2.a + 1) = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: an expression on
    # each side sorts both on their expressions.
    "a full join on two expressions is a merge full join": (
        "RP-1297",
        _ANALYSED,
        "explain select * from e full join e e2 on e.a + 1 = e2.a - 1",
        [
            "Merge Full Join  (cost=129.66..239.66 rows=5000 width=14)",
            "  Merge Cond: (((e.a + 1)) = ((e2.a - 1)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.a + 1))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.a - 1))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: the primary key's
    # side hashed, inner unique, beside the merges reading its index.
    "a full join on an expression key against a primary key hashes it": (
        "RP-1297",
        _ANALYSED,
        "explain select * from k full join e on e.a + 1 = k.a",
        [
            "Hash Full Join  (cost=27.50..45.26 rows=1000 width=14)",
            "  Hash Cond: ((e.a + 1) = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: over a table never
    # analysed, 1,270 rows a side, a merge (`approx_tuple_count`'s
    # 8064.500000000001 tuples, which round up).
    "a full join on an expression key over a table never analysed is a merge full join": (
        "RP-1297",
        _E + ["insert into e select g, 'v' || (g % 10) from generate_series(1, 300) g"],
        "explain select * from e full join e e2 on e.a = e2.a + 1",
        [
            "Merge Full Join  (cost=176.34..327.01 rows=8064 width=72)",
            "  Merge Cond: (e.a = ((e2.a + 1)))",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: e.a",
            "        ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: ((e2.a + 1))",
            "        ->  Seq Scan on e e2  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: ANALYZE counts each
    # side of the hash full join and its Hash's buckets.
    "analyze of a full join on an expression key counts its sides": (
        "RP-1297",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) "
        "select * from e full join e e2 on e.a = e2.a + 1",
        [
            "Hash Full Join (actual rows=1001 loops=1)",
            "  Hash Cond: ((e2.a + 1) = e.a)",
            "  ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: and of the merge,
    # each Sort's method and memory.
    "analyze of a merge full join on an expression key counts its sorts": (
        "RP-1297",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) "
        "select * from e full join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Full Join (actual rows=2000 loops=1)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort (actual rows=1000 loops=1)",
            "        Sort Key: e.b",
            "        Sort Method: quicksort  Memory: 71kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Sort (actual rows=1000 loops=1)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        Sort Method: quicksort  Memory: 79kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: VERBOSE prints a
    # two-table FULL join's target lists (found while working RP-1297).
    "explain verbose of a two-table full join": (
        "RP-1354",
        _ANALYSED,
        "explain (verbose, costs off) select * from e full join e e2 on e.a = e2.a",
        [
            "Hash Full Join",
            "  Output: e.a, e.b, e2.a, e2.b",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b",
            "  ->  Hash",
            "        Output: e2.a, e2.b",
            "        ->  Seq Scan on public.e e2",
            "              Output: e2.a, e2.b",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: and a merge's on an
    # expression key, its Sort's resjunk expression.
    "explain verbose of a full join on an expression key": (
        "RP-1354",
        _ANALYSED,
        "explain verbose select e.b, e2.a from e full join e e2 on e.b = e2.b || 'x'",
        [
            "Merge Full Join  (cost=129.66..224.66 rows=5000 width=7)",
            "  Output: e.b, e2.a",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=3)",
            "        Output: e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=3)",
            "              Output: e.b",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Output: e2.a, e2.b, ((e2.b || 'x'::text))",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on public.e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e2.a, e2.b, (e2.b || 'x'::text)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: an expression of the
    # outer side equal to the inner side's primary key proves it unique
    # (`relation_has_unique_index_for`, found while working RP-1297).
    "an expression key against a primary key is inner unique": (
        "RP-1355",
        _ANALYSED,
        "explain verbose select * from e join k on e.a + 1 = k.a",
        [
            "Hash Join  (cost=27.50..45.26 rows=1000 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Inner Unique: true",
            "  Hash Cond: ((e.a + 1) = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        Output: k.a, k.b",
            "        ->  Seq Scan on public.k  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: k.a, k.b",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: a FULL join on a
    # column key over analysed tables (found while working RP-1297).
    "a full join on a column key over analysed tables is priced": (
        "RP-1356",
        _ANALYSED,
        "explain select * from e full join e e2 on e.a = e2.a",
        [
            "Hash Full Join  (cost=27.50..56.25 rows=1000 width=14)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: beside a join
    # filter a FULL join is a hash full join only (found while working
    # RP-1297).
    "a full join on an expression key beside an inequality is a hash full join": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e full join e e2 on e.b = e2.b || 'x' and e.a < e2.a",
        [
            "Hash Full Join  (cost=27.50..357.50 rows=1667 width=14)",
            "  Hash Cond: (e.b = (e2.b || 'x'::text))",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: the same beside other
    # join kinds and filters (RP-1240).
    "a join on two expression pairs beside an inequality written first is a merge join": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e join e e2 on e.a < e2.a and e.a + 1 = e2.a + 2"
        " and e.b || 'y' = e2.b || 'x'",
        [
            "Merge Join  (cost=129.66..164.97 rows=8 width=14)",
            "  Merge Cond: ((((e.a + 1)) = ((e2.a + 2))) AND"
            " (((e.b || 'y'::text)) = ((e2.b || 'x'::text))))",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e.a + 1)), ((e.b || 'y'::text))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.a + 2)), ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a left join on an expression key beside an inequality is a merge left join": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e left join e e2 on e.b = e2.b || 'x' and e.a < e2.a",
        [
            "Merge Left Join  (cost=129.66..237.16 rows=1667 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a full join on an expression pair beside two filters is a hash full join": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e full join e e2 on e.b || 'y' = e2.b || 'x'"
        " and e.a < e2.a and e.b <> e2.b",
        [
            "Hash Full Join  (cost=27.50..495.00 rows=1500 width=14)",
            "  Hash Cond: ((e.b || 'y'::text) = (e2.b || 'x'::text))",
            "  Join Filter: ((e.a < e2.a) AND (e.b <> e2.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a full join of an expression and a primary key beside an inequality is a hash full join": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e full join k on e.a + 1 = k.a and e.b < k.b",
        [
            "Hash Full Join  (cost=27.50..45.25 rows=1000 width=14)",
            "  Hash Cond: ((e.a + 1) = k.a)",
            "  Join Filter: (e.b < k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an aggregate over a full join on an expression key beside an inequality is priced": (
        "RP-1240",
        _ANALYSED,
        "explain select count(*) from e full join e e2 on e.b = e2.b || 'x' and e.a < e2.a",
        [
            "Aggregate  (cost=361.67..361.68 rows=1 width=8)",
            "  ->  Hash Full Join  (cost=27.50..357.50 rows=1667 width=0)",
            "        Hash Cond: (e.b = (e2.b || 'x'::text))",
            "        Join Filter: (e.a < e2.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a merge on an expression key beside an inequality serves the order by": (
        "RP-1240",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b || 'x' and e.a < e2.a order by e.b",
        [
            "Merge Join  (cost=129.66..237.16 rows=1667 width=14)",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: the merge's keys were
    # read from the whole ON, the inequality with them, which left a plain
    # column merge an unpriced Hash Join (found while working RP-1240).
    "a merge join on a column pair beside an inequality is priced": (
        "RP-1372",
        _E,
        "explain select * from e join e e2 on e.b = e2.b and e.a < e2.a",
        [
            "Merge Join  (cost=176.34..323.83 rows=2688 width=72)",
            "  Merge Cond: (e.b = e2.b)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    "a merge left join on a column pair beside an inequality is priced": (
        "RP-1372",
        _E,
        "explain select * from e left join e e2 on e.b = e2.b and e.a < e2.a",
        [
            "Merge Left Join  (cost=176.34..323.83 rows=2688 width=72)",
            "  Merge Cond: (e.b = e2.b)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Sort Key: e2.b",
            "        ->  Seq Scan on e e2  (cost=0.00..22.70 rows=1270 width=36)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster: an ON inequality left
    # a hash or merge join with no Output lists (found while working
    # RP-1240).
    "explain verbose of a hash join beside an on inequality": (
        "RP-1373",
        _ANALYSED,
        "explain verbose select e.b from e join e e2 on e.a < e2.a and e.b = e2.b",
        [
            "Hash Join  (cost=27.50..1420.00 rows=33333 width=3)",
            "  Output: e.b",
            "  Hash Cond: (e.b = e2.b)",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        Output: e2.a, e2.b",
            "        ->  Seq Scan on public.e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e2.a, e2.b",
        ],
    ),
    "explain verbose of a merge join on an expression beside an on inequality": (
        "RP-1373",
        _ANALYSED,
        "explain verbose select * from e join e e2 on e.b = e2.b || 'x' and e.a < e2.a",
        [
            "Merge Join  (cost=129.66..237.16 rows=1667 width=14)",
            "  Output: e.a, e.b, e2.a, e2.b",
            "  Merge Cond: (e.b = ((e2.b || 'x'::text)))",
            "  Join Filter: (e.a < e2.a)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e.a, e.b",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=7)",
            "        Output: e2.a, e2.b, ((e2.b || 'x'::text))",
            "        Sort Key: ((e2.b || 'x'::text))",
            "        ->  Seq Scan on public.e e2  (cost=0.00..15.00 rows=1000 width=7)",
            "              Output: e2.a, e2.b, (e2.b || 'x'::text)",
        ],
    ),
    "explain verbose of a merge join on a column beside an on expression inequality": (
        "RP-1373",
        _E,
        "explain verbose select e.a from e join e e2 on e.b = e2.b and e.a + 1 < e2.a",
        [
            "Merge Join  (cost=176.34..343.99 rows=2688 width=4)",
            "  Output: e.a",
            "  Merge Cond: (e.b = e2.b)",
            "  Join Filter: ((e.a + 1) < e2.a)",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Output: e.a, e.b",
            "        Sort Key: e.b",
            "        ->  Seq Scan on public.e  (cost=0.00..22.70 rows=1270 width=36)",
            "              Output: e.a, e.b",
            "  ->  Sort  (cost=88.17..91.35 rows=1270 width=36)",
            "        Output: e2.b, e2.a",
            "        Sort Key: e2.b",
            "        ->  Seq Scan on public.e e2  (cost=0.00..22.70 rows=1270 width=36)",
            "              Output: e2.b, e2.a",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1240).
    "a join on an equality beside an on or is priced": (
        "RP-1374",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b and (e.a < e2.a or e.b = 'v1')",
        [
            "Hash Join  (cost=27.50..1670.00 rows=40000 width=14)",
            "  Hash Cond: (e.b = e2.b)",
            "  Join Filter: ((e.a < e2.a) OR (e.b = 'v1'::text))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1240).
    "a limit over a join on an expression key is a nested loop": (
        "RP-1375",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b || 'x' limit 5",
        [
            "Limit  (cost=0.00..17.53 rows=5 width=14)",
            "  ->  Nested Loop  (cost=0.00..17532.50 rows=5000 width=14)",
            "        Join Filter: (e.b = (e2.b || 'x'::text))",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a limit over a join on a column key is priced": (
        "RP-1375",
        _ANALYSED,
        "explain select * from e join e e2 on e.b = e2.b limit 5",
        [
            "Limit  (cost=0.00..0.75 rows=5 width=14)",
            "  ->  Nested Loop  (cost=0.00..15032.50 rows=100000 width=14)",
            "        Join Filter: (e.b = e2.b)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "              ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on a private PostgreSQL 15.20 cluster (found while working
    # RP-1240).
    "analyze of a hash join beside an on inequality counts the rows it removes": (
        "RP-390",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select e.b from e join k on e.a = k.a - 1 and k.b > e.b",
        [
            "Hash Join (actual rows=899 loops=1)",
            "  Hash Cond: ((k.a - 1) = e.a)",
            "  Join Filter: (k.b > e.b)",
            "  Rows Removed by Join Filter: 100",
            "  ->  Seq Scan on k (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 48kB",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # ------------- RP-1133 an anti join against a primary key
    # Measured on PostgreSQL 15.19: a LEFT join keeping only its
    # NULL-extended rows hashes the primary key's side, as against a
    # column with no unique index. It was unpriced: a side whose key a
    # B-tree leads with was refused, its merge and nested loops unweighed.
    "an anti join against a primary key is priced": (
        "RP-1133",
        _ANALYSED,
        "explain select * from e left join k on k.a = e.a where k.a is null",
        [
            "Hash Anti Join  (cost=27.50..46.25 rows=1 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Measured on PostgreSQL 15.19: over an expression key it is a Hash
    # Anti Join on the expression too. It was an unpriced Nested Loop Anti
    # Join with a Join Filter.
    "an anti join on an expression key against a primary key is a hash anti join": (
        "RP-1133",
        _ANALYSED,
        "explain select * from e left join k on k.a = e.a - 1 where k.a is null",
        [
            "Hash Anti Join  (cost=27.50..51.38 rows=500 width=14)",
            "  Hash Cond: ((e.a - 1) = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # ------------- RP-1294 an anti join preserving a primary key
    # Measured on a private PostgreSQL 15.20 cluster: the preserved side's
    # primary key could presort it for a merge, which reading `k_pkey`
    # whole does not make cheaper than hashing `e`. It was unpriced.
    "an anti join preserving a primary key is priced": (
        "RP-1294",
        _ANALYSED,
        "explain select * from k left join e on e.a = k.a where e.a is null",
        [
            "Hash Anti Join  (cost=27.50..46.25 rows=1 width=14)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "an anti join preserving a primary key on an expression is priced": (
        "RP-1294",
        _ANALYSED,
        "explain select * from k left join e on e.a = k.a - 1 where e.a is null",
        [
            "Hash Anti Join  (cost=27.50..51.38 rows=500 width=14)",
            "  Hash Cond: ((k.a - 1) = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # ------------- RP-1295 an anti join probing a primary key's index
    # Measured on a private PostgreSQL 15.20 cluster: four outer rows probe
    # `k_pkey` once each (`final_cost_nestloop`'s JOIN_ANTI with indexed
    # join quals), cheaper than hashing all of `k`.
    "an anti join probing a primary key is a nested loop over its index": (
        "RP-1295",
        _ANALYSED,
        "explain select * from e left join k on k.a = e.a where k.a is null and e.a < 5",
        [
            "Nested Loop Anti Join  (cost=0.28..42.71 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=4 width=7)",
            "        Filter: (a < 5)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "an anti join probing a primary key on an expression is a nested loop over its index": (
        "RP-1295",
        _ANALYSED,
        "explain select * from e left join k on k.a = e.a - 1 where k.a is null and e.a < 5",
        [
            "Nested Loop Anti Join  (cost=0.28..38.68 rows=2 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=4 width=7)",
            "        Filter: (a < 5)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.29 rows=1 width=7)",
            "        Index Cond: (a = (e.a - 1))",
        ],
    ),
    # ------------- RP-1295 its neighbours, measured on a private 15.20
    # cluster over `_ANALYSED_ANTI`.
    # The inner reads no column but its key (`check_index_only`).
    "an anti join reading only a primary key probes it index-only": (
        "RP-1295",
        _ANALYSED_ANTI,
        "explain select e.* from e left join k on k.a = e.a where k.a is null and e.a < 5",
        [
            "Nested Loop Anti Join  (cost=0.28..42.71 rows=1 width=7)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=4 width=7)",
            "        Filter: (a < 5)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..6.29 rows=1 width=4)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    # One outer row more, and hashing `k` is the cheaper path.
    "an anti join past the probe's crossover is a hash anti join": (
        "RP-1295",
        _ANALYSED_ANTI,
        "explain select * from e left join k on k.a = e.a where k.a is null and e.a < 6",
        [
            "Hash Anti Join  (cost=27.50..45.02 rows=1 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=5 width=7)",
            "        Filter: (a < 6)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Each probe counted, one of the four finding nothing.
    "analyze of an anti join probing a primary key": (
        "RP-1295",
        _ANALYSED_ANTI,
        "explain (analyze, costs off, timing off, summary off)"
        " select e.* from e left join k on k.a = e.a - 1"
        " where k.a is null and e.a < 5",
        [
            "Nested Loop Anti Join (actual rows=1 loops=1)",
            "  ->  Seq Scan on e (actual rows=4 loops=1)",
            "        Filter: (a < 5)",
            "        Rows Removed by Filter: 996",
            "  ->  Index Only Scan using k_pkey on k (actual rows=1 loops=4)",
            "        Index Cond: (a = (e.a - 1))",
            "        Heap Fetches: 3",
        ],
    ),
    # One outer row reads the 20 rows once, cheaper than hashing them. It
    # was unpriced.
    "an anti join over a small table is a nested loop": (
        "RP-1461",
        _ANALYSED_ANTI,
        "explain select * from e left join sm on sm.a = e.a where sm.a is null and e.a < 2",
        [
            "Nested Loop Anti Join  (cost=0.00..18.95 rows=1 width=13)",
            "  Join Filter: (sm.a = e.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a < 2)",
            "  ->  Seq Scan on sm  (cost=0.00..1.20 rows=20 width=6)",
        ],
    ),
    # Two outer rows, and hashing is the cheaper, by 0.03.
    "an anti join over a small table past one row is a hash anti join": (
        "RP-1461",
        _ANALYSED_ANTI,
        "explain select * from e left join sm on sm.a = e.a where sm.a is null and e.a < 3",
        [
            "Hash Anti Join  (cost=1.45..18.98 rows=2 width=13)",
            "  Hash Cond: (e.a = sm.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a < 3)",
            "  ->  Hash  (cost=1.20..1.20 rows=20 width=6)",
            "        ->  Seq Scan on sm  (cost=0.00..1.20 rows=20 width=6)",
        ],
    ),
    # `match_unsorted_outer` builds no merge over an unordered outer path,
    # so `k9_pkey` presorts none here. It was weighed as if it did, and the
    # join was unpriced.
    "an anti join against a long primary key is a hash anti join": (
        "RP-1462",
        _ANALYSED_ANTI,
        "explain select * from e left join k9 on k9.a = e.a where k9.a is null and e.b = 'v1'",
        [
            "Hash Anti Join  (cost=242.50..260.38 rows=1 width=13)",
            "  Hash Cond: (e.a = k9.a)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = 'v1'::text)",
            "  ->  Hash  (cost=130.00..130.00 rows=9000 width=6)",
            "        ->  Seq Scan on k9  (cost=0.00..130.00 rows=9000 width=6)",
        ],
    ),
    # The same bound, where the probe wins.
    "an anti join probing a long primary key is a nested loop": (
        "RP-1462",
        _ANALYSED_ANTI,
        "explain select * from e left join k9 on k9.a = e.a where k9.a is null and e.a < 30",
        [
            "Nested Loop Anti Join  (cost=0.29..190.56 rows=1 width=13)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=29 width=7)",
            "        Filter: (a < 30)",
            "  ->  Index Scan using k9_pkey on k9  (cost=0.29..5.96 rows=1 width=6)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    # The filtered scan and everything under the join printed no counts.
    "analyze of an anti join with a filtered outer side": (
        "RP-1464",
        _ANALYSED_ANTI,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e left join k on k.a = e.a"
        " where k.a is null and e.a < 10",
        [
            "Hash Anti Join (actual rows=0 loops=1)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e (actual rows=9 loops=1)",
            "        Filter: (a < 10)",
            "        Rows Removed by Filter: 991",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "        ->  Seq Scan on k (actual rows=1000 loops=1)",
        ],
    ),
    # It is unpriced.
    "an anti join probing a primary key beside a join filter is priced": (
        "RP-1465",
        _ANALYSED_ANTI,
        "explain select * from e left join k on k.a = e.a and k.b <> e.b"
        " where k.a is null and e.a < 5",
        [
            "Nested Loop Anti Join  (cost=0.28..42.72 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=4 width=7)",
            "        Filter: (a < 5)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..6.30 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
            "        Filter: (b <> e.b)",
        ],
    ),
    # It is drawn as a Hash Left Join filtered by the null test.
    "an anti join under an aggregate is an anti join": (
        "RP-1466",
        _ANALYSED_ANTI,
        "explain (costs off)"
        " select count(*) from e left join k on k.a = e.a"
        " where k.a is null and e.a < 5",
        [
            "Aggregate",
            "  ->  Nested Loop Anti Join",
            "        ->  Seq Scan on e",
            "              Filter: (a < 5)",
            "        ->  Index Only Scan using k_pkey on k",
            "              Index Cond: (a = e.a)",
        ],
    ),
    # The same under a Limit.
    "an anti join under a limit is an anti join": (
        "RP-1466",
        _ANALYSED_ANTI,
        "explain (costs off)"
        " select * from e left join k on k.a = e.a"
        " where k.a is null and e.a < 5 limit 1",
        [
            "Limit",
            "  ->  Nested Loop Anti Join",
            "        ->  Seq Scan on e",
            "              Filter: (a < 5)",
            "        ->  Index Scan using k_pkey on k",
            "              Index Cond: (a = e.a)",
        ],
    ),
    # It is unpriced.
    "an anti join probing an index of repeated values is priced": (
        "RP-1467",
        _ANALYSED_ANTI,
        "explain select * from e left join kx on kx.a = e.a where kx.a is null and e.a < 5",
        [
            "Nested Loop Anti Join  (cost=0.28..23.34 rows=4 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=4 width=7)",
            "        Filter: (a < 5)",
            "  ->  Index Scan using kx_a on kx  (cost=0.28..8.43 rows=10 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    # It is unpriced.
    "a merge anti join of two primary keys is priced": (
        "RP-1468",
        _ANALYSED_ANTI,
        "explain select * from k left join k9 on k9.a = k.a where k9.a is null",
        [
            "Merge Anti Join  (cost=0.56..90.34 rows=1 width=13)",
            "  Merge Cond: (k.a = k9.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            "  ->  Index Scan using k9_pkey on k9  (cost=0.29..286.29 rows=9000 width=6)",
        ],
    ),
    # ------------- RP-902 a reduced LEFT join's one-sided ON conjunct
    # A WHERE rejecting the nullable side's NULLs makes the join inner,
    # and the ON's conjunct over one side is pushed to its scan.
    "a left join reduced to inner pushes its one-sided on conjunct": (
        "RP-902",
        _ANALYSED,
        "explain (costs off) select * from e left join e e2"
        " on e.a <> e2.a and e.a > 990 where e2.b = 'v1'",
        [
            "Nested Loop",
            "  Join Filter: (e.a <> e2.a)",
            "  ->  Seq Scan on e e2",
            "        Filter: (b = 'v1'::text)",
            "  ->  Materialize",
            "        ->  Seq Scan on e",
            "              Filter: (a > 990)",
        ],
    ),
    # ------------- RP-903 a BETWEEN among a join's ON conjuncts
    # Expanded to its two comparisons and flattened into the qual list.
    "a between among a join's on conjuncts is flattened": (
        "RP-903",
        _ANALYSED,
        "explain select * from e left join e e2 on e.a <> e2.a and e.a between 10 and 20",
        [
            "Nested Loop Left Join  (cost=0.00..20032.50 rows=10989 width=14)",
            "  Join Filter: ((e.a <> e2.a) AND (e.a >= 10) AND (e.a <= 20))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The cheaper order would put e outer; a LEFT join cannot.
    "nested loop left join, the smaller side outer": (
        "RP-329",
        _ANALYSED_SMALL,
        "explain select * from zs left join e on e.a < zs.a",
        [
            "Nested Loop Left Join  (cost=0.00..168.60 rows=3333 width=13)",
            "  Join Filter: (e.a < zs.a)",
            "  ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=6)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "nested loop left join into a primary key's table": (
        "RP-329",
        _ANALYSED,
        "explain select k.a from e left join k on e.a <> k.a",
        [
            "Nested Loop Left Join  (cost=0.00..15032.50 rows=999000 width=4)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "hash join": (
        "RP-330",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b",
        [
            "Hash Join  (cost=27.50..1170.00 rows=100000 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "hash join on a skewed column": (
        "RP-330",
        _SKEWED,
        "explain select * from e join k on e.b = k.b",
        [
            "Hash Join  (cost=27.50..251.00 rows=8100 width=13)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=6)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "hash join over nulls": (
        "RP-330",
        _NULLS,
        "explain select * from k join e on k.b = e.b",
        [
            "Hash Join  (cost=27.50..925.75 rows=71450 width=14)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "hash join hashing the left table": (
        "RP-359",
        _NULLS,
        "explain select * from e join k on e.b = k.b",
        [
            "Hash Join  (cost=27.50..925.75 rows=71450 width=14)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "hash join reading one side's column": (
        "RP-361",
        _ANALYSED,
        "explain select e.a from e join k on e.b = k.b",
        [
            "Hash Join  (cost=27.50..1170.00 rows=100000 width=4)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=3)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    "a projected LEFT join hashed as a right join": (
        "RP-362",
        _NULLS,
        "explain select e.a from e left join k on e.b = k.b",
        [
            "Hash Right Join  (cost=27.50..925.75 rows=71450 width=4)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a projected join under a WHERE": (
        "RP-362",
        _NULLS,
        "explain select e.a from e join k on e.b = k.b where e.a = 3",
        [
            "Hash Join  (cost=17.51..36.97 rows=71 width=4)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
            "  ->  Hash  (cost=17.50..17.50 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 3)",
        ],
    ),
    "a projected cross join": (
        "RP-362",
        _NULLS,
        "explain select e.a, k.a from e, k",
        [
            "Nested Loop  (cost=0.00..12532.50 rows=1000000 width=8)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a projected join whose WHERE fixes the key": (
        "RP-363",
        _NULLS,
        "explain select e.a from e join k on e.b = k.b where e.b = 'v1'",
        [
            "Nested Loop  (cost=0.00..214.00 rows=14300 width=4)",
            "  ->  Seq Scan on k  (cost=0.00..17.50 rows=143 width=3)",
            "        Filter: (b = 'v1'::text)",
            "  ->  Materialize  (cost=0.00..18.00 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a projected LEFT join reduced by its WHERE": (
        "RP-365",
        _NULLS,
        "explain select e.a from e left join k on e.b = k.b where k.a = 3",
        [
            "Hash Join  (cost=17.51..36.97 rows=71 width=4)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=1 width=3)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=1 width=3)",
            "              Filter: (a = 3)",
        ],
    ),
    "a projected LEFT join whose WHERE fixes the outer key": (
        "RP-364",
        _NULLS,
        "explain select e.a from e left join k on e.b = k.b where e.b = 'v1'",
        [
            "Hash Right Join  (cost=18.75..197.48 rows=14300 width=4)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..17.50 rows=143 width=3)",
            "        Filter: (b = 'v1'::text)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    "a projected join PostgreSQL merges": (
        "RP-366",
        _SKEWED,
        "explain select e.a from e join k on e.b = k.b where e.a > 10 and k.a <= 400",
        [
            "Merge Join  (cost=101.55..148.70 rows=3208 width=4)",
            "  Merge Cond: (k.b = e.b)",
            "  ->  Sort  (cost=34.79..35.79 rows=400 width=3)",
            "        Sort Key: k.b",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=400 width=3)",
            "              Filter: (a <= 400)",
            "  ->  Sort  (cost=66.76..69.23 rows=990 width=6)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=990 width=6)",
            "              Filter: (a > 10)",
        ],
    ),
    "a RIGHT join reduced by its WHERE": (
        "RP-365",
        _NULLS,
        "explain select k.a from e right join k on e.b = k.b where e.a = 7",
        [
            "Hash Join  (cost=17.51..36.97 rows=71 width=4)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=1 width=3)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=3)",
            "              Filter: (a = 7)",
        ],
    ),
    "a join with a WHERE on each side": (
        "RP-365",
        _NULLS,
        "explain select * from e join k on e.b = k.b where e.a > 10 and k.a < 900",
        [
            "Hash Join  (cost=29.88..833.87 rows=63591 width=14)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..17.50 rows=899 width=7)",
            "        Filter: (a < 900)",
            "  ->  Hash  (cost=17.50..17.50 rows=990 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=990 width=7)",
            "              Filter: (a > 10)",
        ],
    ),
    "a LEFT join PostgreSQL merges": (
        "RP-366",
        _SKEW_MOST,
        "explain select e.a from e left join k on e.b = k.b",
        [
            "Merge Left Join  (cost=129.66..166.16 rows=2100 width=4)",
            "  Merge Cond: (e.b = k.b)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=6)",
            "        Sort Key: e.b",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=6)",
            "  ->  Sort  (cost=64.83..67.33 rows=1000 width=3)",
            "        Sort Key: k.b",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    "a join whose filtered side is an index scan": (
        "RP-369",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b where k.a = 5",
        [
            "Hash Join  (cost=8.30..27.04 rows=100 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.29..8.29 rows=1 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 5)",
        ],
    ),
    # The same side under a narrower select list, and under a LEFT join
    # the WHERE reduces to an inner one (RP-369).
    "a join's index-scan side of the columns read": (
        "RP-369",
        _ANALYSED,
        "explain select e.a from e join k on e.b = k.b where k.a = 5",
        [
            "Hash Join  (cost=8.30..27.04 rows=100 width=4)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.29..8.29 rows=1 width=3)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=3)",
            "              Index Cond: (a = 5)",
        ],
    ),
    "a reduced left join's index-scan side": (
        "RP-369",
        _ANALYSED,
        "explain select * from e left join k on e.b = k.b where k.a = 5",
        [
            "Hash Join  (cost=8.30..27.04 rows=100 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.29..8.29 rows=1 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 5)",
        ],
    ),
    "a join whose index-scan side reads a key range": (
        "RP-371",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b where k.a < 5",
        [
            "Hash Join  (cost=8.40..34.90 rows=400 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.35..8.35 rows=4 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.35 rows=4 width=7)",
            "              Index Cond: (a < 5)",
        ],
    ),
    "a key fixed by a constant over an index-scan side": (
        "RP-376",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b where k.a = 5 and k.b = 'v5'",
        [
            "Nested Loop  (cost=0.28..26.79 rows=100 width=14)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
            "        Filter: (b = 'v5'::text)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = 'v5'::text)",
        ],
    ),
    "a key fixed by a constant over an indexed table's sequential scan": (
        "RP-376",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b where k.b = 'v5'",
        [
            "Nested Loop  (cost=0.00..160.25 rows=10000 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = 'v5'::text)",
            "  ->  Materialize  (cost=0.00..18.00 rows=100 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v5'::text)",
        ],
    ),
    "a key fixed on the other side of an index-scan side": (
        "RP-376",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b where e.b = 'v5' and k.a = 5",
        [
            "Nested Loop  (cost=0.28..26.79 rows=100 width=14)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
            "        Filter: (b = 'v5'::text)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = 'v5'::text)",
        ],
    ),
    "a comma join's key fixed over an index-scan side": (
        "RP-376",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and k.a = 5 and k.b = 'v5'",
        [
            "Nested Loop  (cost=0.28..26.79 rows=100 width=14)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
            "        Filter: (b = 'v5'::text)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = 'v5'::text)",
        ],
    ),
    "a join on a key a B-tree leads with": (
        "RP-377",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a unique key with the other side filtered": (
        "RP-377",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where e.b = 'v3'",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=14)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    "a join on a unique key whose indexed side is filtered": (
        "RP-381",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a where k.b = 'v3'",
        [
            "Hash Join  (cost=18.75..36.39 rows=100 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    "a left join on a unique key": (
        "RP-381",
        _ANALYSED,
        "explain select * from e left join k on e.a = k.a",
        [
            "Hash Left Join  (cost=27.50..45.14 rows=1000 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join on a unique key with a join filter": (
        "RP-381",
        _ANALYSED,
        "explain select * from e join k on e.a = k.a and e.b < k.b",
        [
            "Hash Join  (cost=27.50..45.12 rows=333 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  Join Filter: (e.b < k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a comma join's equality over an index-scan side": (
        "RP-372",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and k.a = 5",
        [
            "Hash Join  (cost=8.30..27.04 rows=100 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.29..8.29 rows=1 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "              Index Cond: (a = 5)",
        ],
    ),
    "a comma join's equality over two sequential scans": (
        "RP-372",
        _ANALYSED,
        "explain select e.a from e, k where e.b = k.b",
        [
            "Hash Join  (cost=27.50..1170.00 rows=100000 width=4)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=3)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    "a comma join's two equalities": (
        "RP-374",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and e.a = k.a",
        [
            "Hash Join  (cost=30.00..50.25 rows=100 width=14)",
            "  Hash Cond: ((e.b = k.b) AND (e.a = k.a))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a JOIN ON's two equalities": (
        "RP-374",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b and e.a = k.a",
        [
            "Hash Join  (cost=30.00..50.25 rows=100 width=14)",
            "  Hash Cond: ((e.b = k.b) AND (e.a = k.a))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join clause written inner side first": (
        "RP-373",
        _ANALYSED,
        "explain select * from e join k on k.b = e.b",
        [
            "Hash Join  (cost=27.50..1170.00 rows=100000 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join's equality with an inequality beside it": (
        "RP-375",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b and e.a < k.a",
        [
            "Hash Join  (cost=27.50..1420.00 rows=33333 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # The comma form plans alike: PostgreSQL makes an inner join's WHERE
    # and ON quals one list (RP-375).
    "a comma join's equality with an inequality beside it": (
        "RP-375",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and e.a < k.a",
        [
            "Hash Join  (cost=27.50..1420.00 rows=33333 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # Two inequalities, one over an expression: each scales the rows by
    # DEFAULT_INEQ_SEL, and each operator is paid on every matched pair.
    "a join's equality with two inequalities beside it": (
        "RP-375",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b and e.a + 1 < k.a and e.a > k.a",
        [
            "Hash Join  (cost=27.50..1920.00 rows=11111 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: ((e.a > k.a) AND ((e.a + 1) < k.a))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a comma join's equality with two inequalities beside it": (
        "RP-375",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and e.a + 1 < k.a and e.a > k.a",
        [
            "Hash Join  (cost=27.50..1920.00 rows=11111 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: ((e.a > k.a) AND ((e.a + 1) < k.a))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a LEFT join's equality with an inequality beside it": (
        "RP-379",
        _ANALYSED,
        "explain select * from e left join k on e.b = k.b and e.a < k.a",
        [
            "Hash Left Join  (cost=27.50..1420.00 rows=33333 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: (e.a < k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join's equality with a not-equal beside it": (
        "RP-379",
        _ANALYSED,
        "explain select * from e join k on e.b = k.b and e.a <> k.a",
        [
            "Hash Join  (cost=27.50..1420.00 rows=99900 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a comma join's equality with a not-equal beside it": (
        "RP-379",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and e.a <> k.a",
        [
            "Hash Join  (cost=27.50..1420.00 rows=99900 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a LEFT join's equality with a not-equal beside it": (
        "RP-379",
        _ANALYSED,
        "explain select * from e left join k on e.b = k.b and e.a <> k.a",
        [
            "Hash Left Join  (cost=27.50..1420.00 rows=99900 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: (e.a <> k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a LEFT join's equality with two inequalities beside it": (
        "RP-379",
        _ANALYSED,
        "explain select * from e left join k on e.b = k.b and e.a < k.a and e.a + 1 > k.a",
        [
            "Hash Left Join  (cost=27.50..1920.00 rows=11111 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  Join Filter: ((e.a < k.a) AND ((e.a + 1) > k.a))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "insert": (
        "RP-331",
        _ANALYSED,
        "explain insert into e values (1, 'x')",
        [
            "Insert on e  (cost=0.00..0.01 rows=0 width=0)",
            "  ->  Result  (cost=0.00..0.01 rows=1 width=36)",
        ],
    ),
    "update": (
        "RP-331",
        _ANALYSED,
        "explain update e set b = 'y' where a = 1",
        [
            "Update on e  (cost=0.00..17.50 rows=0 width=0)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=38)",
            "        Filter: (a = 1)",
        ],
    ),
    "delete": (
        "RP-331",
        _ANALYSED,
        "explain delete from e where a = 1",
        [
            "Delete on e  (cost=0.00..17.50 rows=0 width=0)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=6)",
            "        Filter: (a = 1)",
        ],
    ),
    "insert of some columns": (
        "RP-331",
        _EC,
        "explain insert into e(a) values (1)",
        [
            "Insert on e  (cost=0.00..0.01 rows=0 width=0)",
            "  ->  Result  (cost=0.00..0.01 rows=1 width=74)",
        ],
    ),
    "update of every row": (
        "RP-331",
        _EC,
        "explain update e set c = 'q'",
        [
            "Update on e  (cost=0.00..16.00 rows=0 width=0)",
            "  ->  Seq Scan on e  (cost=0.00..16.00 rows=1000 width=44)",
        ],
    ),
    "update of two columns": (
        "RP-331",
        _EC,
        "explain update e set b = 'y', c = 'w' where a < 5",
        [
            "Update on e  (cost=0.00..18.50 rows=0 width=0)",
            "  ->  Seq Scan on e  (cost=0.00..18.50 rows=4 width=76)",
            "        Filter: (a < 5)",
        ],
    ),
    "delete of every row": (
        "RP-331",
        _EC,
        "explain delete from e",
        [
            "Delete on e  (cost=0.00..16.00 rows=0 width=0)",
            "  ->  Seq Scan on e  (cost=0.00..16.00 rows=1000 width=6)",
        ],
    ),
    "a seq scan beneath another node": (
        "RP-332",
        _ANALYSED,
        "explain select * from e where a < 10 order by b",
        [
            "Sort  (cost=17.64..17.67 rows=9 width=7)",
            "  Sort Key: b",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=9 width=7)",
            "        Filter: (a < 10)",
        ],
    ),
    "a seq scan of an expression": (
        "RP-333",
        _ANALYSED,
        "explain select a + 1 from e",
        ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=4)"],
    ),
    "expressions over a filtered scan": (
        "RP-333",
        _ANALYSED,
        "explain select a, a * 2 + 1, b from e where a < 10",
        [
            "Seq Scan on e  (cost=0.00..17.55 rows=9 width=11)",
            "  Filter: (a < 10)",
        ],
    ),
    "a constant in the select list": (
        "RP-333",
        _ANALYSED,
        "explain select 1 from e",
        ["Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)"],
    ),
    "a text expression": (
        "RP-333",
        _ANALYSED,
        "explain select b || 'x' from e",
        ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=32)"],
    ),
    "a folded constant expression": (
        "RP-333",
        _ANALYSED,
        "explain select 1 + 2, a from e",
        ["Seq Scan on e  (cost=0.00..15.00 rows=1000 width=8)"],
    ),
    # ------------- RP-339 a user table's index path, chosen (fixed)
    "an index scan with a filter": (
        "RP-339",
        _ANALYSED,
        "explain select * from k where a = 5 and b = 'v5'",
        [
            "Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "  Index Cond: (a = 5)",
            "  Filter: (b = 'v5'::text)",
        ],
    ),
    "an index scan of a key range": (
        "RP-339",
        _ANALYSED,
        "explain select * from k where a < 3",
        [
            "Index Scan using k_pkey on k  (cost=0.28..8.31 rows=2 width=7)",
            "  Index Cond: (a < 3)",
        ],
    ),
    "an index scan of a composite index's leading column": (
        "RP-339",
        _N,
        "explain select * from n where a = 7",
        [
            "Index Scan using n_ab on n  (cost=0.28..8.30 rows=1 width=11)",
            "  Index Cond: (a = 7)",
        ],
    ),
    "a bitmap heap scan of a user table": (
        "RP-339",
        _N,
        "explain select * from n where b = 7",
        [
            "Bitmap Heap Scan on n  (cost=5.06..34.31 rows=100 width=11)",
            "  Recheck Cond: (b = 7)",
            "  ->  Bitmap Index Scan on n_b  (cost=0.00..5.03 rows=100 width=0)",
            "        Index Cond: (b = 7)",
        ],
    ),
    # ------------- RP-378 a user table's index paths not yet chosen
    "a bitmap or of a key's two equalities": (
        "RP-378",
        _ANALYSED,
        "explain select * from k where a = 5 or a = 6",
        [
            "Bitmap Heap Scan on k  (cost=8.57..12.80 rows=2 width=7)",
            "  Recheck Cond: ((a = 5) OR (a = 6))",
            "  ->  BitmapOr  (cost=8.57..8.57 rows=2 width=0)",
            "        ->  Bitmap Index Scan on k_pkey  (cost=0.00..4.28 rows=1 width=0)",
            "              Index Cond: (a = 5)",
            "        ->  Bitmap Index Scan on k_pkey  (cost=0.00..4.28 rows=1 width=0)",
            "              Index Cond: (a = 6)",
        ],
    ),
    "an index-only scan under a computed select list": (
        "RP-378",
        _ANALYSED,
        "explain select a + 1 from k where a = 5",
        [
            "Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (a = 5)",
        ],
    ),
    "an index scan of a composite index's two columns": (
        "RP-378",
        _N,
        "explain select * from n where a = 7 and b = 7",
        [
            "Index Scan using n_ab on n  (cost=0.28..8.30 rows=1 width=11)",
            "  Index Cond: ((a = 7) AND (b = 7))",
        ],
    ),
    # RP-378's regression scenarios, measured on a private 15.19 cluster.
    "a bitmap or whose arm holds a clause no index serves": (
        "RP-378",
        _ANALYSED,
        "explain select * from k where (a = 5 and b = 'v1') or a = 6",
        [
            "Bitmap Heap Scan on k  (cost=8.57..12.81 rows=1 width=7)",
            "  Recheck Cond: ((a = 5) OR (a = 6))",
            "  Filter: (((a = 5) AND (b = 'v1'::text)) OR (a = 6))",
            "  ->  BitmapOr  (cost=8.57..8.57 rows=2 width=0)",
            "        ->  Bitmap Index Scan on k_pkey  (cost=0.00..4.28 rows=1 width=0)",
            "              Index Cond: (a = 5)",
            "        ->  Bitmap Index Scan on k_pkey  (cost=0.00..4.28 rows=1 width=0)",
            "              Index Cond: (a = 6)",
        ],
    ),
    "a bitmap or with an arm on a composite index's two columns": (
        "RP-378",
        _N,
        "explain select * from n where (a = 7 and b = 7) or a = 9",
        [
            "Bitmap Heap Scan on n  (cost=8.58..12.60 rows=1 width=11)",
            "  Recheck Cond: (((a = 7) AND (b = 7)) OR (a = 9))",
            "  ->  BitmapOr  (cost=8.58..8.58 rows=1 width=0)",
            "        ->  Bitmap Index Scan on n_ab  (cost=0.00..4.29 rows=1 width=0)",
            "              Index Cond: ((a = 7) AND (b = 7))",
            "        ->  Bitmap Index Scan on n_ab  (cost=0.00..4.29 rows=1 width=0)",
            "              Index Cond: (a = 9)",
        ],
    ),
    "a composite index's in list and a later equality": (
        "RP-378",
        _N,
        "explain select * from n where a in (1, 2, 3) and b = 2",
        [
            "Index Scan using n_ab on n  (cost=0.28..16.89 rows=1 width=11)",
            "  Index Cond: ((a = ANY ('{1,2,3}'::integer[])) AND (b = 2))",
        ],
    ),
    "a composite index's later range, in key order": (
        "RP-378",
        _N,
        "explain select * from n where a = 7 and b > 3",
        [
            "Index Scan using n_ab on n  (cost=0.28..8.30 rows=1 width=11)",
            "  Index Cond: ((a = 7) AND (b > 3))",
        ],
    ),
    "an index-only scan turned off": (
        "RP-378",
        _ANALYSED + ["set enable_indexonlyscan = off"],
        "explain select a from k where a = 5",
        [
            "Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (a = 5)",
        ],
    ),
    # ------------- RP-382 a node over a user table's index path, unpriced
    "a sort over a user table's bitmap scan": (
        "RP-382",
        _N,
        "explain select * from n where b = 7 order by a",
        [
            "Sort  (cost=37.63..37.88 rows=100 width=11)",
            "  Sort Key: a",
            "  ->  Bitmap Heap Scan on n  (cost=5.06..34.31 rows=100 width=11)",
            "        Recheck Cond: (b = 7)",
            "        ->  Bitmap Index Scan on n_b  (cost=0.00..5.03 rows=100 width=0)",
            "              Index Cond: (b = 7)",
        ],
    ),
    "a limit over a user table's index scan": (
        "RP-382",
        _ANALYSED,
        "explain select * from k where a = 5 limit 1",
        [
            "Limit  (cost=0.28..8.29 rows=1 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
        ],
    ),
    "a count over a user table's bitmap scan": (
        "RP-382",
        _N,
        "explain select count(*) from n where b = 7",
        [
            "Aggregate  (cost=34.56..34.57 rows=1 width=8)",
            "  ->  Bitmap Heap Scan on n  (cost=5.06..34.31 rows=100 width=0)",
            "        Recheck Cond: (b = 7)",
            "        ->  Bitmap Index Scan on n_b  (cost=0.00..5.03 rows=100 width=0)",
            "              Index Cond: (b = 7)",
        ],
    ),
    "a count over a user table's index-only scan": (
        "RP-382",
        _ANALYSED,
        "explain select count(*) from k where a = 5",
        [
            "Aggregate  (cost=8.29..8.30 rows=1 width=8)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=0)",
            "        Index Cond: (a = 5)",
        ],
    ),
    # A LIMIT of a twentieth of the rows: the Seq Scan starts cheaper
    # (`get_cheapest_fractional_path`), not the cheapest-total bitmap scan.
    "a limit that reads a fraction of an indexed table": (
        "RP-382",
        _N,
        "explain select * from n where b = 7 limit 5",
        [
            "Limit  (cost=0.00..4.53 rows=5 width=11)",
            "  ->  Seq Scan on n  (cost=0.00..90.50 rows=100 width=11)",
            "        Filter: (b = 7)",
        ],
    ),
    "a limit above an index scan's rows": (
        "RP-382",
        _ANALYSED,
        "explain select * from k where a < 50 limit 100",
        [
            "Limit  (cost=0.28..9.13 rows=49 width=7)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..9.13 rows=49 width=7)",
            "        Index Cond: (a < 50)",
        ],
    ),
    # n_ab gives the order, but sorting the bitmap scan is cheaper.
    "a sort an index could give, cheaper sorted": (
        "RP-382",
        _N,
        "explain select * from n where a < 100 order by a",
        [
            "Sort  (cost=37.57..37.82 rows=99 width=11)",
            "  Sort Key: a",
            "  ->  Bitmap Heap Scan on n  (cost=5.05..34.29 rows=99 width=11)",
            "        Recheck Cond: (a < 100)",
            "        ->  Bitmap Index Scan on n_ab  (cost=0.00..5.02 rows=99 width=0)",
            "              Index Cond: (a < 100)",
        ],
    ),
    "a sort over a user table's index scan": (
        "RP-382",
        _ANALYSED,
        "explain select * from k where a = 5 order by b",
        [
            "Sort  (cost=8.30..8.31 rows=1 width=7)",
            "  Sort Key: b",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
        ],
    ),
    # ------------- RP-386 EXPLAIN ANALYZE of a join's children
    # Fixed: a join's children print their own actual rows and loops, a
    # parameterized inner index-only scan its Heap Fetches, a Hash its
    # table and a nested loop its Rows Removed by Join Filter.
    "analyze of a nested loop's children": (
        "RP-386",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select k.a from e, k where e.a < k.a",
        [
            "Nested Loop (actual rows=499500 loops=1)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Index Only Scan using k_pkey on k (actual rows=500 loops=1000)",
            "        Index Cond: (a > e.a)",
            "        Heap Fetches: 499500",
        ],
    ),
    "analyze of a hash join's children": (
        "RP-386",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e join e e2 on e.a = e2.a",
        [
            "Hash Join (actual rows=1000 loops=1)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=1000 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "        ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
        ],
    ),
    "analyze of a materialized nested loop's join filter": (
        "RP-386",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off) select * from s, e where s.a < e.a",
        [
            "Nested Loop (actual rows=29535 loops=1)",
            "  Join Filter: (s.a < e.a)",
            "  Rows Removed by Join Filter: 465",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Materialize (actual rows=30 loops=1000)",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    "analyze of a hash join of a narrower inner side": (
        "RP-386",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join e on e.a = s.a",
        [
            "Hash Right Join (actual rows=30 loops=1)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=30 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 10kB",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    # ------------- RP-389 a LEFT nested loop's Join Filter count
    "analyze of a left nested loop's join filter": (
        "RP-389",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join e on s.a < e.a",
        [
            "Nested Loop Left Join (actual rows=29535 loops=1)",
            "  Join Filter: (s.a < e.a)",
            "  Rows Removed by Join Filter: 465",
            "  ->  Seq Scan on s (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=1000 loops=30)",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Written inner side first: the filter is still run as PostgreSQL wrote it.
    "analyze of a left nested loop's join filter, inner side first": (
        "RP-389",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join e on e.a > s.a",
        [
            "Nested Loop Left Join (actual rows=29535 loops=1)",
            "  Join Filter: (e.a > s.a)",
            "  Rows Removed by Join Filter: 465",
            "  ->  Seq Scan on s (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=1000 loops=30)",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # ------------- RP-390 a join over a scan with its own Filter
    # Split from RP-390 and fixed: a join's scans count the rows their
    # Filter rejects (`nfiltered1`), and the join's counts are over the
    # rows they kept.
    "analyze of a nested loop over a filtered scan": (
        "RP-386",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s join e on s.a < e.a where e.b = 'v1'",
        [
            "Nested Loop (actual rows=2940 loops=1)",
            "  Join Filter: (s.a < e.a)",
            "  Rows Removed by Join Filter: 60",
            "  ->  Seq Scan on e (actual rows=100 loops=1)",
            "        Filter: (b = 'v1'::text)",
            "        Rows Removed by Filter: 900",
            "  ->  Materialize (actual rows=30 loops=100)",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    # Split from RP-390 and fixed: the Materialized inner's Filter too.
    "analyze of a nested loop over two filtered scans": (
        "RP-386",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s join e on s.a < e.a where e.b = 'v1' and s.a > 20",
        [
            "Nested Loop (actual rows=970 loops=1)",
            "  Join Filter: (s.a < e.a)",
            "  Rows Removed by Join Filter: 30",
            "  ->  Seq Scan on e (actual rows=100 loops=1)",
            "        Filter: (b = 'v1'::text)",
            "        Rows Removed by Filter: 900",
            "  ->  Materialize (actual rows=10 loops=100)",
            "        ->  Seq Scan on s (actual rows=10 loops=1)",
            "              Filter: (a > 20)",
            "              Rows Removed by Filter: 20",
        ],
    ),
    # Split from RP-390 and fixed: a LEFT join's Join Filter of any shape,
    # evaluated per pair as `ExecQual` runs it.
    "analyze of a left nested loop over an expression filter": (
        "RP-389",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join e on s.a + 1 < e.a",
        [
            "Nested Loop Left Join (actual rows=29505 loops=1)",
            "  Join Filter: ((s.a + 1) < e.a)",
            "  Rows Removed by Join Filter: 495",
            "  ->  Seq Scan on s (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=1000 loops=30)",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # Fixed: a LEFT join's ON conjunct over its nullable side alone was
    # part of its Join Filter; it is that side's scan Filter
    # (`distribute_qual_to_rels`).
    "analyze of a left nested loop over an expression filter and a filtered inner": (
        "RP-395",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join e on s.a * 40 > e.a and e.b = 'v3'",
        [
            "Nested Loop Left Join (actual rows=1800 loops=1)",
            "  Join Filter: ((s.a * 40) > e.a)",
            "  Rows Removed by Join Filter: 1200",
            "  ->  Seq Scan on s (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=100 loops=30)",
            "        ->  Seq Scan on e (actual rows=100 loops=1)",
            "              Filter: (b = 'v3'::text)",
            "              Rows Removed by Filter: 900",
        ],
    ),
    # A LEFT join's ON conjunct over one table of an inner join on its
    # nullable side is that table's scan Filter too (RP-397, fixed); the
    # join above the inner join was searched over its cheapest path, which
    # put it outer of a Hash Right Join (RP-978, fixed).
    "a left join's ON conjunct over a table of an inner join it null-extends": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off)"
        " select * from s left join (e join k on e.a < k.a) on s.a = e.a and k.b = 'v3'",
        [
            "Hash Right Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Nested Loop",
            "        Join Filter: (e.a < k.a)",
            "        ->  Seq Scan on e",
            "        ->  Materialize",
            "              ->  Seq Scan on k",
            "                    Filter: (b = 'v3'::text)",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    # Where the join search keeps the written order, the conjunct prints
    # on its scan as PostgreSQL places it (RP-397, fixed).
    "a left join's ON conjunct over the hashed table of an inner join": (
        "RP-397:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s left join (e join s s2 on e.a = s2.a)"
        " on s.a = e.a and s2.c = 'xx'",
        [
            "Hash Left Join",
            "  Hash Cond: (s.a = e.a)",
            "  ->  Seq Scan on s",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = s2.a)",
            "              ->  Seq Scan on e",
            "              ->  Hash",
            "                    ->  Seq Scan on s s2",
            "                          Filter: (c = 'xx'::text)",
        ],
    ),
    # An inner join's one-table ON conjunct under an outer join is its
    # table's scan Filter, beside the outer join's own (RP-393, fixed).
    "an inner join's one-table ON conjunct under an outer join": (
        "RP-393:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s left join"
        " (e join s s2 on e.a = s2.a and s2.c = 'xx') on s.a = s2.a and e.b = 'v3'",
        [
            "Hash Left Join",
            "  Hash Cond: (s.a = s2.a)",
            "  ->  Seq Scan on s",
            "  ->  Hash",
            "        ->  Hash Join",
            "              Hash Cond: (e.a = s2.a)",
            "              ->  Seq Scan on e",
            "                    Filter: (b = 'v3'::text)",
            "              ->  Hash",
            "                    ->  Seq Scan on s s2",
            "                          Filter: (c = 'xx'::text)",
        ],
    ),
    # A join's scan Filter in PostgreSQL's qual order (RP-398, fixed): an
    # equality to a constant after the rest (`generate_base_implied_equalities`), as a
    # lone scan prints it (found while working RP-395).
    "a joined scan's filter puts its equality to a constant last": (
        "RP-398",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s join e on s.a < e.a where e.b = 'v3' and e.a > 5",
        [
            "Nested Loop",
            "  Join Filter: (s.a < e.a)",
            "  ->  Seq Scan on e",
            "        Filter: ((a > 5) AND (b = 'v3'::text))",
            "  ->  Materialize",
            "        ->  Seq Scan on s",
        ],
    ),
    # The same for a LEFT join the WHERE reduces to an inner one: its ON
    # conjunct over the nullable side joins that scan's list (RP-398).
    "a reduced left join's scan filter puts its equality to a constant last": (
        "RP-398",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s left join e on s.a < e.a and e.b = 'v3' where e.a > 5",
        [
            "Nested Loop",
            "  Join Filter: (s.a < e.a)",
            "  ->  Seq Scan on e",
            "        Filter: ((a > 5) AND (b = 'v3'::text))",
            "  ->  Materialize",
            "        ->  Seq Scan on s",
        ],
    ),
    # BETWEEN is two quals of the scan's one list, printed flat (found
    # while working RP-395).
    "a scan's between is two flat conjuncts": (
        "RP-399",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where a between 15 and 55 and b <> 'v3'",
        [
            "Seq Scan on e",
            "  Filter: ((a >= 15) AND (a <= 55) AND (b <> 'v3'::text))",
        ],
    ),
    # RP-399's regression scenarios, measured on a private 15.19 cluster:
    # a joined scan's BETWEEN is flat too, an index takes its two clauses
    # as two Index Conds, and a BETWEEN over a LEFT join's nullable side
    # proves it non-NULL as its two clauses do (`reduce_outer_joins`).
    "a joined scan's between is two flat conjuncts": (
        "RP-399",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s join e on s.a = e.a"
        " where e.a between 15 and 55 and e.b <> 'v3'",
        [
            "Hash Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "        Filter: ((a >= 15) AND (a <= 55) AND (b <> 'v3'::text))",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    "a where between over a left join's nullable side makes it inner": (
        "RP-399",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s left join e on s.a = e.a where e.a between 15 and 55",
        [
            "Hash Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "        Filter: ((a >= 15) AND (a <= 55))",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    "a composite index's between is two index conds": (
        "RP-399",
        _N,
        "explain select * from n where a between 7 and 9 and b = 3",
        [
            "Index Scan using n_ab on n  (cost=0.28..8.33 rows=1 width=11)",
            "  Index Cond: ((a >= 7) AND (a <= 9) AND (b = 3))",
        ],
    ),
    "a composite index's second column between": (
        "RP-399",
        _N,
        "explain (costs off) select * from n where a = 7 and b between 1 and 3",
        [
            "Index Scan using n_ab on n",
            "  Index Cond: ((a = 7) AND (b >= 1) AND (b <= 3))",
        ],
    ),
    # NOT BETWEEN is an OR, which costs its two operators: after a
    # cheaper conjunct (`order_qual_clauses`; found while working RP-399).
    "a scan filter's or after a cheaper conjunct": (
        "RP-406",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where a not between 15 and 55 and b <> 'v3'",
        [
            "Seq Scan on e",
            "  Filter: ((b <> 'v3'::text) AND ((a < 15) OR (a > 55)))",
        ],
    ),
    # A strict operator over a NULL constant folded to NULL
    # (`eval_const_expressions`), and a NULL qual is a constant false:
    # no scan at all (found while working RP-399). The table has no
    # primary key, and the plan named `e_pkey`.
    "a comparison with a null constant is a false one-time filter": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where a = null",
        ["Result", "  One-Time Filter: false"],
    ),
    "a between with a null bound is a false one-time filter": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where a between null and 15 and b <> 'v3'",
        ["Result", "  One-Time Filter: false"],
    ),
    # The rest of RP-409's simplification, each measured on a private
    # 15.19 cluster: an OR drops a NULL arm and is gone with a TRUE one,
    # an AND with a FALSE is false, a null test of a NULL is TRUE, and
    # the dummy relation sits under an Aggregate, a join or a DELETE.
    "an or drops its null arm": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where a = null or b = 'v3'",
        ["Seq Scan on e", "  Filter: (b = 'v3'::text)"],
    ),
    "an or with a true arm is no filter": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where a > 5 or true",
        ["Seq Scan on e"],
    ),
    "an and with a false arm is a false one-time filter": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where a > 5 and false",
        ["Result", "  One-Time Filter: false"],
    ),
    "a constant false where on a table without a primary key": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where false",
        ["Result", "  One-Time Filter: false"],
    ),
    "a null test of a null comparison is true": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where a = null is null",
        ["Seq Scan on e"],
    ),
    "an aggregate over a dummy relation": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select count(*) from e where a = null",
        ["Aggregate", "  ->  Result", "        One-Time Filter: false"],
    ),
    "a join with a null comparison is dummy": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e join k on e.a = k.a where k.a = null",
        ["Result", "  One-Time Filter: false"],
    ),
    "a delete with a null comparison scans nothing": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) delete from e where a = null",
        ["Delete on e", "  ->  Result", "        One-Time Filter: false"],
    ),
    "two constants and a null are one false filter": (
        "RP-409",
        _ANALYSED,
        "explain (costs off) select * from e where a = 1 and a = 2 and null",
        ["Result", "  One-Time Filter: false"],
    ),
    "analyze of a dummy relation": (
        "RP-409",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select * from e where a = null",
        ["Result (actual rows=0 loops=1)", "  One-Time Filter: false"],
    ),
    # Nodes above a dummy relation are still priced, and its Result keeps
    # a join's width (found while working RP-409).
    "an aggregate over a dummy relation is priced": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select count(*) from e where a = null",
        [
            "Aggregate  (cost=0.00..0.01 rows=1 width=8)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=0)",
            "        One-Time Filter: false",
        ],
    ),
    "a dummy join keeps its width": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select * from e, k where e.a = null",
        ["Result  (cost=0.00..0.00 rows=0 width=14)", "  One-Time Filter: false"],
    ),
    # Only the columns the join carries count; one table made dummy is
    # width 0, excluded before `set_rel_width` (measured on 15.19).
    "a dummy join keeps the width of what it carries": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select e.b from e, k where e.a = null",
        ["Result  (cost=0.00..0.00 rows=0 width=3)", "  One-Time Filter: false"],
    ),
    "a dummy relation alone is width zero": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select * from e where a = null",
        ["Result  (cost=0.00..0.00 rows=0 width=0)", "  One-Time Filter: false"],
    ),
    "a sort over a dummy relation is priced": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select * from e where a = null order by b",
        [
            "Sort  (cost=0.01..0.02 rows=0 width=36)",
            "  Sort Key: b",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=0)",
            "        One-Time Filter: false",
        ],
    ),
    # PostgreSQL 15.19 prices any plain aggregate over a dummy relation
    # (`cost_agg` AGG_PLAIN over no rows): a sum's transition and final
    # functions, not only a count's (found while working RP-420).
    "a sum over a dummy relation is priced": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select sum(a) from e where a = null",
        [
            "Aggregate  (cost=0.00..0.01 rows=1 width=8)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=0)",
            "        One-Time Filter: false",
        ],
    ),
    # Each result type's width, duplicate aggregates kept in the width
    # (found while working RP-420).
    "an avg, a min and a max over a dummy relation are priced": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select avg(a), min(b), max(a) from e where a = null",
        [
            "Aggregate  (cost=0.00..0.01 rows=1 width=68)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=0)",
            "        One-Time Filter: false",
        ],
    ),
    "repeated aggregates over a dummy relation are priced": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select sum(a), avg(a), avg(a), avg(a), avg(a), avg(a) from e where a = null",
        [
            "Aggregate  (cost=0.00..0.01 rows=1 width=168)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=0)",
            "        One-Time Filter: false",
        ],
    ),
    "a count over a dummy join is priced": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select count(*) from e x join e y on x.a = y.a where x.a = null",
        [
            "Aggregate  (cost=0.00..0.01 rows=1 width=8)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=0)",
            "        One-Time Filter: false",
        ],
    ),
    "a sum over a dummy join keeps the join's width": (
        "RP-420:fixed",
        _ANALYSED,
        "explain select sum(x.a), max(y.b) from e x join e y on x.a = y.a where x.a = null",
        [
            "Aggregate  (cost=0.00..0.01 rows=1 width=40)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=7)",
            "        One-Time Filter: false",
        ],
    ),
    "an update of a dummy relation keeps its result's width": (
        "RP-420:fixed",
        _ANALYSED,
        "explain update e set b = 'x' where a = null",
        [
            "Update on e  (cost=0.00..0.00 rows=0 width=0)",
            "  ->  Result  (cost=0.00..0.00 rows=0 width=38)",
            "        One-Time Filter: false",
        ],
    ),
    # `eval_const_expressions` folds a COALESCE's constant arguments
    # (found while working RP-409).
    "a coalesce drops its null arguments": (
        "RP-421",
        _ANALYSED,
        "explain (costs off) select * from e where coalesce(null, a) = 1",
        ["Seq Scan on e", "  Filter: (COALESCE(a) = 1)"],
    ),
    "a coalesce of a constant first folds": (
        "RP-421",
        _ANALYSED,
        "explain (costs off) select * from e where coalesce(1, a) = 1",
        ["Seq Scan on e"],
    ),
    # `pull_up_subqueries` merged a simple FROM-subquery into its parent
    # (found while working RP-409, fixed by RP-422).
    "a plain from-subquery is pulled up": (
        "RP-422",
        _ANALYSED,
        "explain (costs off) select * from (select * from e where a > 5) s",
        ["Seq Scan on e", "  Filter: (a > 5)"],
    ),
    # An uncorrelated subquery is an InitPlan run once, which the qual reads
    # as `$0`; in a join's ON it is pushed to the scan it constrains (found
    # while working RP-438).
    "an uncorrelated subquery is an initplan": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from e where b = (select 'v3'::text)",
        [
            "Seq Scan on e  (cost=0.01..17.51 rows=100 width=7)",
            "  Filter: (b = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
        ],
    ),
    # Each sublink is its own InitPlan, numbered in order; an inequality
    # to an unknown value is DEFAULT_INEQ_SEL, `<>` the complement of
    # `var_eq_non_const` (measured on 15.19).
    "two uncorrelated subqueries are two initplans": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from e where a > (select 5) and b = (select 'v3'::text)",
        [
            "Seq Scan on e  (cost=0.02..20.02 rows=33 width=7)",
            "  Filter: ((a > $0) AND (b = $1))",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  InitPlan 2 (returns $1)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
        ],
    ),
    "an initplan beside a constant qual": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select a, b from e where a > 5 and b <> (select 'v3'::text)",
        [
            "Seq Scan on e  (cost=0.01..20.01 rows=896 width=7)",
            "  Filter: ((a > 5) AND (b <> $0))",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
        ],
    ),
    "a join's on subquery is an initplan on its scan": (
        "RP-440:fixed",
        _ANALYSED,
        "explain (costs off) select * from e left join k"
        " on e.a = k.a and k.b = (select 'v3'::text)",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = k.a)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
            "              Filter: (b = $0)",
        ],
    ),
    # A node above an InitPlan's scan was priced, the InitPlan's cost on
    # the top node only, measured on 15.19 (RP-440, fixed).
    "a sort above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select a from e where b = (select 'v3'::text) order by a",
        [
            "Sort  (cost=20.83..21.08 rows=100 width=4)",
            "  Sort Key: e.a",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "        Filter: (b = $0)",
        ],
    ),
    # An aggregate over an InitPlan's scan had a Subquery Scan between
    # them, measured on 15.19 (RP-440, fixed).
    "an aggregate over an initplan's scan is not a subquery scan": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select count(*) from e where b = (select 'v3'::text)",
        [
            "Aggregate  (cost=17.76..17.77 rows=1 width=8)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=0)",
            "        Filter: (b = $0)",
        ],
    ),
    # A Limit over an InitPlan's scan is priced, the InitPlan's cost on the
    # top node only, measured on 15.19 (RP-440).
    "a limit above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select a from e where b = (select 'v3'::text) limit 5",
        [
            "Limit  (cost=0.01..0.89 rows=5 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "        Filter: (b = $0)",
        ],
    ),
    # The Limit's OFFSET, and a LIMIT 0 counted as 1, over an InitPlan's
    # scan, measured on 15.19 (RP-440).
    "a limit and offset above an initplan's scan are priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select a from e where b = (select 'v3'::text) limit 5 offset 20",
        [
            "Limit  (cost=3.51..4.38 rows=5 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "        Filter: (b = $0)",
        ],
    ),
    "an offset above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select a from e where b = (select 'v3'::text) offset 20",
        [
            "Limit  (cost=3.51..17.51 rows=80 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "        Filter: (b = $0)",
        ],
    ),
    "a limit 0 above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select a from e where b = (select 'v3'::text) limit 0",
        [
            "Limit  (cost=0.01..0.18 rows=1 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "        Filter: (b = $0)",
        ],
    ),
    # An aggregate other than a count over an InitPlan's scan, measured on
    # 15.19 (RP-440).
    "a sum above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select sum(a) from e where b = (select 'v3'::text)",
        [
            "Aggregate  (cost=17.76..17.77 rows=1 width=8)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "        Filter: (b = $0)",
        ],
    ),
    # A Limit above a Sort above an InitPlan's scan was unpriced, the Sort
    # bounded by the LIMIT, measured on 15.19 (RP-440, fixed).
    "a limit above a sort above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select a from e where b = (select 'v3'::text) order by a limit 5",
        [
            "Limit  (cost=19.17..19.18 rows=5 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Sort  (cost=19.16..19.41 rows=100 width=4)",
            "        Sort Key: e.a",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "              Filter: (b = $0)",
        ],
    ),
    # A GROUP BY hashed above an InitPlan's scan, measured on 15.19
    # (RP-440): the executor's FROM subquery was merged away.
    "a group by above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, count(*) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=19.18..19.28 rows=10 width=11)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=3)",
            "        Filter: (a > $0)",
        ],
    ),
    # A grouped sum hashed above an InitPlan's scan, measured on 15.19
    # (RP-440): grouped aggregates other than counts were unpriced.
    "a grouped sum above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, sum(a) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=19.18..19.28 rows=10 width=11)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    # Grouped aggregates other than counts above an InitPlan's scan,
    # measured on 15.20 (RP-440): an avg's final function runs once a
    # group, and identical calls share one transition state
    # (`find_compatible_agg`), each still its own output column.
    "a grouped avg above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, avg(a) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=19.18..19.30 rows=10 width=35)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    "grouped min, max and count above an initplan's scan are priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, min(a), max(a), count(*) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=20.84..20.94 rows=10 width=19)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    "a repeated grouped sum above an initplan's scan shares one state": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, sum(a), sum(a) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=19.18..19.28 rows=10 width=19)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    "a repeated grouped count above an initplan's scan shares one state": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, count(*), count(*) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=19.18..19.28 rows=10 width=19)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=3)",
            "        Filter: (a > $0)",
        ],
    ),
    # Grouped bool_and / bool_or above an InitPlan's scan, measured on
    # 15.20 (RP-440): neither has a final function.
    "grouped bool_and and bool_or above an initplan's scan are priced": (
        "RP-440:fixed",
        _ANALYSED
        + [
            "create table bt (a int, b text, c bool)",
            "insert into bt select g, 'v' || (g % 10), g % 2 = 0 from generate_series(1, 1000) g",
            "analyze bt",
        ],
        "explain select b, bool_and(c), bool_or(c) from bt where a > (select 5) group by b",
        [
            "HashAggregate  (cost=20.01..20.11 rows=10 width=5)",
            "  Group Key: bt.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on bt  (cost=0.00..17.50 rows=333 width=4)",
            "        Filter: (a > $0)",
        ],
    ),
    # A grouped sum over an expression above an InitPlan's scan, measured
    # on 15.20 (RP-440): the argument's cost was not priced.
    "a grouped sum of an expression above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, sum(a + 1) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=20.01..20.11 rows=10 width=11)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    # A GROUP BY of an expression above an InitPlan's scan, measured on
    # 15.20 (RP-440): it was unpriced, its key printed `upper`.
    "a group by of an expression above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select upper(b), count(*) from e where a > (select 5) group by upper(b)",
        [
            "HashAggregate  (cost=20.01..20.13 rows=10 width=40)",
            "  Group Key: upper(e.b)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..18.33 rows=333 width=32)",
            "        Filter: (a > $0)",
        ],
    ),
    # Two identical sums of an expression share one transition state
    # (`find_compatible_agg`), its argument priced once; measured on 15.20
    # (RP-440).
    "two identical sums of an expression above an initplan's scan share a state": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, sum(a + 1), sum(a + 1) from e where a > (select 5) group by b",
        [
            "HashAggregate  (cost=20.01..20.11 rows=10 width=19)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    # A column key beside an operator expression key, the groups counted
    # over both columns, measured on 15.20 (RP-440).
    "a column and an expression key above an initplan's scan are priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, a % 3, count(*) from e where a > (select 5) group by b, a % 3",
        [
            "HashAggregate  (cost=20.84..25.00 rows=333 width=15)",
            "  Group Key: e.b, (e.a % 3)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..18.33 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    # A plain aggregate of an expression over an InitPlan's scan, measured
    # on 15.20 (RP-440): it was unpriced.
    "a plain sum of an expression over an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select sum(a + 1), count(*) from e where a > (select 5)",
        [
            "Aggregate  (cost=20.01..20.02 rows=1 width=16)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=4)",
            "        Filter: (a > $0)",
        ],
    ),
    # A GROUP BY of an expression with no InitPlan, measured on 15.20
    # (RP-1310).
    "a group by of an expression is priced": (
        "RP-1310",
        _ANALYSED,
        "explain select upper(b), count(*) from e group by upper(b)",
        [
            "HashAggregate  (cost=22.50..22.62 rows=10 width=40)",
            "  Group Key: upper(b)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1000 width=32)",
        ],
    ),
    # A grouped sum above an InitPlan's scan of a table with an index the
    # keys do not lead, measured on 15.20 (RP-440).
    "a grouped sum above an initplan's scan of an indexed table is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select b, sum(a) from k where a > (select 5) group by b",
        [
            "HashAggregate  (cost=19.18..19.28 rows=10 width=11)",
            "  Group Key: k.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on k  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    # An InitPlan's parameter as an index qual, the paths above its scan,
    # and what is not drawn yet, measured on 15.20 (RP-440).
    "an initplan's equality on an indexed column is an index scan": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from k where a = (select 5)",
        [
            "Index Scan using k_pkey on k  (cost=0.29..8.30 rows=1 width=7)",
            "  Index Cond: (a = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    "an initplan's equality beside another qual keeps it a filter": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from k where a = (select 5) and b = 'v3'",
        [
            "Index Scan using k_pkey on k  (cost=0.29..8.30 rows=1 width=7)",
            "  Index Cond: (a = $0)",
            "  Filter: (b = 'v3'::text)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    "an initplan's equality prints last in an index cond": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from k where a = (select 5) and a > 3",
        [
            "Index Scan using k_pkey on k  (cost=0.29..8.30 rows=1 width=7)",
            "  Index Cond: ((a > 3) AND (a = $0))",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    "an initplan's bound pairs with a constant one": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from k where (select 5) < a and a < 50",
        [
            "Index Scan using k_pkey on k  (cost=0.29..8.39 rows=5 width=7)",
            "  Index Cond: ((a > $0) AND (a < 50))",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    "two initplans' bounds pair into a range": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from e where a > (select 5) and a < (select 50)",
        [
            "Seq Scan on e  (cost=0.02..20.02 rows=5 width=7)",
            "  Filter: ((a > $0) AND (a < $1))",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  InitPlan 2 (returns $1)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    "a column coerced to an initplan's type has no statistics": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from k where a = (select 5.0::float8)",
        [
            "Seq Scan on k  (cost=0.01..20.01 rows=5 width=7)",
            "  Filter: ((a)::double precision = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=8)",
        ],
    ),
    "an initplan's equality is a bitmap heap scan": (
        "RP-440:fixed",
        _INITPLAN_INDEXED,
        "explain select * from g where c = (select 5)",
        [
            "Bitmap Heap Scan on g  (cost=4.45..56.90 rows=20 width=11)",
            "  Recheck Cond: (c = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Bitmap Index Scan on g_c  (cost=0.00..4.44 rows=20 width=0)",
            "        Index Cond: (c = $0)",
        ],
    ),
    "a limit over an initplan's index scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from k where a = (select 5) limit 1",
        [
            "Limit  (cost=0.29..8.30 rows=1 width=7)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = $0)",
        ],
    ),
    "a sort over an initplan's index scan is priced": (
        "RP-440:fixed",
        _INITPLAN_INDEXED,
        "explain select * from g where a = (select 5) order by c",
        [
            "Sort  (cost=8.32..8.33 rows=1 width=11)",
            "  Sort Key: g.c",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Index Scan using g_pkey on g  (cost=0.29..8.30 rows=1 width=11)",
            "        Index Cond: (a = $0)",
        ],
    ),
    "an initplan's scan read backwards replaces the sort": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select * from k x where a > (select 5) order by a desc",
        [
            "Index Scan Backward using k_pkey on k x  (cost=0.29..19.11 rows=333 width=7)",
            "  Index Cond: (a > $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    "a sort stays over an index whose best cost loses": (
        "RP-440:fixed",
        _INDEXED_TEXT,
        "explain select * from i where a > (select 5) order by b",
        [
            "Sort  (cost=31.46..32.29 rows=333 width=7)",
            "  Sort Key: i.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on i  (cost=0.00..17.50 rows=333 width=7)",
            "        Filter: (a > $0)",
        ],
    ),
    "a count over an initplan's index only scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select count(*) from k where a = (select 5)",
        [
            "Aggregate  (cost=8.30..8.31 rows=1 width=8)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=0)",
            "        Index Cond: (a = $0)",
        ],
    ),
    "a distinct above an initplan's index scan is priced": (
        "RP-440:fixed",
        _INITPLAN_INDEXED,
        "explain select distinct b from g where a > (select 5)",
        [
            "HashAggregate  (cost=253.64..253.74 rows=10 width=3)",
            "  Group Key: g.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Index Scan using g_pkey on g  (cost=0.29..236.96 rows=6667 width=3)",
            "        Index Cond: (a > $0)",
        ],
    ),
    "a grouped sum above an initplan's index scan is priced": (
        "RP-440:fixed",
        _INITPLAN_INDEXED,
        "explain select b, sum(a) from g where a > (select 5) group by b",
        [
            "HashAggregate  (cost=270.31..270.41 rows=10 width=11)",
            "  Group Key: g.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Index Scan using g_pkey on g  (cost=0.29..236.96 rows=6667 width=7)",
            "        Index Cond: (a > $0)",
        ],
    ),
    "an initplan's scan of a table never analysed is an index scan": (
        "RP-440:fixed",
        _NEVER_ANALYSED,
        "explain select * from k where a = (select 5)",
        [
            "Index Scan using k_pkey on k  (cost=0.16..8.18 rows=1 width=36)",
            "  Index Cond: (a = $0)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
        ],
    ),
    "a seq scan within the fuzz of an index scan is kept": (
        "RP-1493:fixed",
        _ANALYSED,
        "explain select * from k where a > 667 and b = 'v3'",
        [
            "Seq Scan on k  (cost=0.00..20.00 rows=33 width=7)",
            "  Filter: ((a > 667) AND (b = 'v3'::text))",
        ],
    ),
    "a group by an initplan's equality fixes is a groupaggregate": (
        "RP-440",
        _ANALYSED,
        "explain select b, sum(a) from k where b = (select 'v3'::text) group by b",
        [
            "GroupAggregate  (cost=0.01..18.11 rows=10 width=11)",
            "  Group Key: k.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = $0)",
        ],
    ),
    "a group by over one initplan row is a sorted groupaggregate": (
        "RP-440",
        _ANALYSED,
        "explain select b, count(*) from k where a = (select 5) group by b",
        [
            "GroupAggregate  (cost=8.31..8.33 rows=1 width=11)",
            "  Group Key: k.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Sort  (cost=8.30..8.31 rows=1 width=3)",
            "        Sort Key: k.b",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=3)",
            "              Index Cond: (a = $0)",
        ],
    ),
    "a distinct above an initplan's scan in index order is a unique": (
        "RP-440",
        _ANALYSED,
        "explain select distinct a from k where a > (select 5)",
        [
            "Unique  (cost=0.29..19.95 rows=333 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..19.10 rows=333 width=4)",
            "        Index Cond: (a > $0)",
        ],
    ),
    "a min of an expression above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select min(a + 1) from e where a > (select 5)",
        [
            "Aggregate  (cost=19.18..19.19 rows=1 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=4)",
            "        Filter: (a > $0)",
        ],
    ),
    # A min PostgreSQL reads as the index's first row
    # (`preprocess_minmax_aggregates`), measured on 15.20.
    "a min of an indexed column reads the index's first row": (
        "RP-1494",
        _ANALYSED,
        "explain select min(a) from k where a > 5",
        [
            "Result  (cost=0.32..0.33 rows=1 width=4)",
            "  InitPlan 1 (returns $0)",
            "    ->  Limit  (cost=0.28..0.32 rows=1 width=4)",
            "          ->  Index Only Scan using k_pkey on k  (cost=0.28..48.18 rows=995 width=4)",
            "                Index Cond: ((a IS NOT NULL) AND (a > 5))",
        ],
    ),
    # A SELECT DISTINCT of two columns hashed above an InitPlan's scan,
    # measured on 15.19 (RP-440).
    "a two-column distinct above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select distinct a, b from e where b = (select 'v3'::text)",
        [
            "HashAggregate  (cost=18.01..19.01 rows=100 width=7)",
            "  Group Key: e.a, e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "        Filter: (b = $0)",
        ],
    ),
    # A SELECT DISTINCT over an InitPlan's range comparison, measured on
    # 15.19 (RP-440).
    "a distinct above an initplan's range scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select distinct b from e where a > (select 5)",
        [
            "HashAggregate  (cost=18.34..18.44 rows=10 width=3)",
            "  Group Key: e.b",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=4)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=333 width=3)",
            "        Filter: (a > $0)",
        ],
    ),
    # A SELECT DISTINCT hashed above an InitPlan's scan, measured on 15.19
    # (RP-440).
    "a distinct above an initplan's scan is priced": (
        "RP-440:fixed",
        _ANALYSED,
        "explain select distinct a from e where b = (select 'v3'::text)",
        [
            "HashAggregate  (cost=17.76..18.76 rows=100 width=4)",
            "  Group Key: e.a",
            "  InitPlan 1 (returns $0)",
            "    ->  Result  (cost=0.00..0.01 rows=1 width=32)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=4)",
            "        Filter: (b = $0)",
        ],
    ),
    # A table whose only index is a composite one, its WHERE constraining
    # both columns (found while working RP-399).
    "a table's only index composite": (
        "RP-410:fixed",
        [
            "create table t2 (a int, b int, c text)",
            "insert into t2 select g, g % 50, 'x' || (g % 7) from generate_series(1, 5000) g",
            "create index t2_ab on t2 (a, b)",
            "analyze t2",
        ],
        "explain select * from t2 where a = 15 and b = 3",
        [
            "Index Scan using t2_ab on t2  (cost=0.28..8.30 rows=1 width=11)",
            "  Index Cond: ((a = 15) AND (b = 3))",
        ],
    ),
    # An IN or EXISTS subquery was pulled up into a semi join
    # (`convert_ANY_sublink_to_join`, `convert_EXISTS_sublink_to_join`;
    # found while working RP-399). Aliases print on the Hash Cond and
    # scans, `= any` is IN, and an inner side unique on its column is an
    # inner join (`reduce_unique_semijoins`, still open), measured on 15.19.
    "an = any subquery over an alias is a hash semi join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e x where a = any (select a from s)",
        [
            "Hash Semi Join",
            "  Hash Cond: (x.a = s.a)",
            "  ->  Seq Scan on e x",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    "an exists subquery over an alias is a hash semi join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where exists (select 1 from s t where e.a = t.a)",
        [
            "Hash Semi Join",
            "  Hash Cond: (e.a = t.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on s t",
        ],
    ),
    "a hash semi join is priced": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where a in (select a from s)",
        [
            "Hash Semi Join  (cost=1.68..19.63 rows=30 width=7)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=1.30..1.30 rows=30 width=4)",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=4)",
        ],
    ),
    # The inner side the larger, and text keys with MCV lists
    # (`eqjoinsel_semi`'s MCV branch), measured on 15.19 (RP-411).
    "a hash semi join over the larger inner side is priced": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from s where a in (select a from e)",
        [
            "Hash Semi Join  (cost=27.50..29.21 rows=30 width=20)",
            "  Hash Cond: (s.a = e.a)",
            "  ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a hash semi join on text keys with mcv lists is priced": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where b in (select c from s)",
        [
            "Hash Semi Join  (cost=1.68..30.43 rows=1000 width=7)",
            "  Hash Cond: (e.b = s.c)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=1.30..1.30 rows=30 width=16)",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=16)",
        ],
    ),
    # Cheaper as the inner join of the inner side made unique
    # (`create_unique_path`), which `add_path` kept, measured on 15.19.
    "a semi join cheaper unique-ified is a hash join over a hashaggregate": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where b in (select b from k)",
        [
            "Hash Join  (cost=17.73..46.48 rows=1000 width=7)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.60..17.60 rows=10 width=3)",
            "        ->  HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
            "              Group Key: k.b",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    # The sublink ANDed with a qual over the outer relation, which filters
    # its scan, was printed as the scan, measured on 15.19 (RP-411, fixed).
    "a sublink anded with an outer qual is planned as a join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where b in (select b from k) and a > 5",
        [
            "Hash Join  (cost=17.73..48.91 rows=995 width=7)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=995 width=7)",
            "        Filter: (a > 5)",
            "  ->  Hash  (cost=17.60..17.60 rows=10 width=3)",
            "        ->  HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
            "              Group Key: k.b",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    # The sublink ANDed with an outer qual over a unique inner column: the
    # inner join `reduce_unique_semijoins` makes of it, its outer side
    # filtered, measured on 15.19.
    "a unique in subquery anded with an outer qual is an inner join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where a in (select a from k) and b = 'v3'",
        [
            "Hash Join  (cost=18.75..38.50 rows=100 width=7)",
            "  Hash Cond: (k.a = e.a)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    # An EXISTS ANDed with an outer qual, measured on 15.19.
    "an exists anded with an outer qual is planned as a join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where exists (select 1 from k where k.b = e.b) and a < 100",
        [
            "Hash Join  (cost=17.73..36.59 rows=99 width=7)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=99 width=7)",
            "        Filter: (a < 100)",
            "  ->  Hash  (cost=17.60..17.60 rows=10 width=3)",
            "        ->  HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
            "              Group Key: k.b",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    # An outer qual over an expression beside the sublink: its scan's
    # filter is priced with the expression's cost, measured on 15.19.
    "a sublink anded with an outer expression qual is planned as a join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where b in (select b from k) and length(b) > 1 and a > 5",
        [
            "Hash Join  (cost=17.73..44.79 rows=332 width=7)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=332 width=7)",
            "        Filter: ((a > 5) AND (length(b) > 1))",
            "  ->  Hash  (cost=17.60..17.60 rows=10 width=3)",
            "        ->  HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
            "              Group Key: k.b",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    # A scan's filter in `order_qual_clauses`' order, a built-in call
    # costing its `procost`, measured on 15.19 (RP-411).
    "a scan's filter puts a cheaper qual before a call": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where length(b) > 1 and a > 5",
        [
            "Seq Scan on e  (cost=0.00..22.50 rows=332 width=7)",
            "  Filter: ((a > 5) AND (length(b) > 1))",
        ],
    ),
    # A sublink whose subquery has its own WHERE, measured on 15.19.
    "an in subquery with its own where is planned as a join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where b in (select b from k where a > 500)",
        [
            "Hash Join  (cost=18.98..47.73 rows=1000 width=7)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=18.85..18.85 rows=10 width=3)",
            "        ->  HashAggregate  (cost=18.75..18.85 rows=10 width=3)",
            "              Group Key: k.b",
            "              ->  Seq Scan on k  (cost=0.00..17.50 rows=500 width=3)",
            "                    Filter: (a > 500)",
        ],
    ),
    # Over a unique column, the inner join keeps the subquery's WHERE on
    # the inner scan, measured on 15.19 (RP-411).
    "an in subquery with its own where over a unique column is an inner join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where a in (select a from k where b = 'v3')",
        [
            "Hash Join  (cost=18.75..36.39 rows=100 width=7)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=4)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    # An IN subquery whose WHERE an index reads printed a zero-cost Hash
    # Semi Join over a Seq Scan; its side is that Index Scan, made unique,
    # measured on 15.19 (RP-411, fixed).
    "an in subquery read through an index is planned as a join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where b in (select b from k where a > 990)",
        [
            "Hash Join  (cost=8.61..37.36 rows=1000 width=7)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.54..8.54 rows=6 width=3)",
            "        ->  HashAggregate  (cost=8.47..8.54 rows=6 width=3)",
            "              Group Key: k.b",
            "              ->  Index Scan using k_pkey on k  (cost=0.28..8.45 rows=10 width=3)",
            "                    Index Cond: (a > 990)",
        ],
    ),
    # The same over a wider index range, measured on 15.19 (RP-411).
    "an in subquery over an index range is planned as a join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where b in (select b from k where a < 20)",
        [
            "Hash Join  (cost=8.86..37.61 rows=1000 width=7)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.74..8.74 rows=9 width=3)",
            "        ->  HashAggregate  (cost=8.65..8.74 rows=9 width=3)",
            "              Group Key: k.b",
            "              ->  Index Scan using k_pkey on k  (cost=0.28..8.61 rows=19 width=3)",
            "                    Index Cond: (a < 20)",
        ],
    ),
    # An IN whose two sides compare expressions was planned as the join of
    # the inner side made unique on its expression, as 15.19 plans it
    # (RP-411).
    "an in subquery comparing expressions is planned as a join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where a::bigint in (select a::bigint + 0 from k where b = 'v3')",
        [
            "Hash Join  (cost=20.00..45.25 rows=500 width=7)",
            "  Hash Cond: ((e.a)::bigint = ((k.a)::bigint + 0))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=18.75..18.75 rows=100 width=4)",
            "        ->  HashAggregate  (cost=17.75..18.75 rows=100 width=4)",
            "              Group Key: ((k.a)::bigint + 0)",
            "              ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=4)",
            "                    Filter: (b = 'v3'::text)",
        ],
    ),
    # An expression over the inner column has no statistics, its default
    # 200 distinct values clamped to the inner side's 100 rows, which makes
    # it no default (`eqjoinsel_semi`): 100 of the 1,000 outer rows match
    # (RP-411).
    "an in subquery of an expression over a filtered side clamps its distinct count": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where a in (select a + 0 from k where b = 'v3')",
        [
            "Hash Join  (cost=20.00..38.98 rows=100 width=7)",
            "  Hash Cond: (e.a = (k.a + 0))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=18.75..18.75 rows=100 width=4)",
            "        ->  HashAggregate  (cost=17.75..18.75 rows=100 width=4)",
            "              Group Key: (k.a + 0)",
            "              ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=4)",
            "                    Filter: (b = 'v3'::text)",
        ],
    ),
    # Calls of a string function on each side, the inner grouped by its
    # call into the column's ten groups (RP-411).
    "an in subquery comparing function calls is planned as a join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where upper(b) in (select lower(b) from k)",
        [
            "Hash Join  (cost=17.73..42.29 rows=500 width=7)",
            "  Hash Cond: (upper(e.b) = lower(k.b))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.60..17.60 rows=10 width=3)",
            "        ->  HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
            "              Group Key: lower(k.b)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    # The subquery's WHERE naming its relation by its alias filters the
    # inner scan as the bare column would (RP-411).
    "an in subquery whose where names its alias is a hash semi join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where a in (select a from e e2 where e2.b = 'v3')",
        [
            "Hash Semi Join  (cost=18.75..37.49 rows=100 width=7)",
            "  Hash Cond: (e.a = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=100 width=4)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    # An IN across types compares through the cross-type `int8 = int4`,
    # measured on 15.19 (RP-411): the inner column is unique, so the inner
    # join.
    "an in subquery across types is planned as a join": (
        "RP-411:fixed",
        _ANALYSED,
        "explain select * from e where a::bigint in (select a from k)",
        [
            "Hash Join  (cost=27.50..45.26 rows=1000 width=7)",
            "  Hash Cond: ((e.a)::bigint = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Across types PostgreSQL coerces the int4 side to float8 (`=` is
    # `float8eq`, no cross-type member hashes the two), measured on 15.20:
    # the scan was printed (RP-411, fixed).
    "an in subquery coercing its outer side is a hash semi join": (
        "RP-411:fixed",
        _CROSS_TYPE,
        "explain select * from e where a in (select a from f)",
        [
            "Hash Semi Join  (cost=28.50..52.38 rows=500 width=7)",
            "  Hash Cond: ((e.a)::double precision = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    # The shapes over `_COERCED` below were measured on a private 15.20.
    # The inner side coerced, the cheaper path its unique-ified one, grouped
    # by the cast (RP-411).
    "an in subquery coercing its inner side is a hash join over its aggregate": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from f where a in (select a from e)",
        [
            "Hash Join  (cost=40.00..64.88 rows=500 width=11)",
            "  Hash Cond: (f.a = (e.a)::double precision)",
            "  ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=11)",
            "  ->  Hash  (cost=27.50..27.50 rows=1000 width=4)",
            "        ->  HashAggregate  (cost=17.50..27.50 rows=1000 width=4)",
            "              Group Key: (e.a)::double precision",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # An EXISTS's correlation coerces as an IN's comparison does (RP-411).
    "an exists coercing its outer side is a hash semi join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from e where exists (select 1 from f where f.a = e.a)",
        [
            "Hash Semi Join  (cost=28.50..52.38 rows=500 width=7)",
            "  Hash Cond: ((e.a)::double precision = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "a not exists coercing its outer side is a hash anti join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from e where not exists (select 1 from f where f.a = e.a)",
        [
            "Hash Anti Join  (cost=28.50..52.38 rows=500 width=7)",
            "  Hash Cond: ((e.a)::double precision = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "a not exists coercing its inner side is a hash anti join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from f where not exists (select 1 from e where f.a = e.a)",
        [
            "Hash Anti Join  (cost=27.50..134.88 rows=500 width=11)",
            "  Hash Cond: (f.a = (e.a)::double precision)",
            "  ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=11)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # The cast is one more operator over an expression (RP-411).
    "an in subquery coercing an expression is a hash semi join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from e where a + 1 in (select a from f)",
        [
            "Hash Semi Join  (cost=28.50..53.06 rows=500 width=7)",
            "  Hash Cond: (((e.a + 1))::double precision = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "an in subquery comparing a cast to real with a float8 is a hash semi join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from e where a::real in (select a from f)",
        [
            "Hash Semi Join  (cost=28.50..52.38 rows=500 width=7)",
            "  Hash Cond: ((e.a)::real = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    # `float48eq` hashes a real with a float8, neither coerced (RP-411).
    "an in subquery across the float types is a priced hash semi join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from r where a in (select a from f)",
        [
            "Hash Semi Join  (cost=28.50..57.25 rows=1000 width=7)",
            "  Hash Cond: (r.a = f.a)",
            "  ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "a join across the float types is a priced hash join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from r join f on r.a = f.a",
        [
            "Hash Join  (cost=27.50..57.25 rows=1000 width=18)",
            "  Hash Cond: (f.a = r.a)",
            "  ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=11)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # An int4 against a real is `float84eq`: the int4 side alone is cast (RP-411).
    "an in subquery of an integer over a real is a hash semi join": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from e where a in (select a from r)",
        [
            "Hash Semi Join  (cost=27.50..51.38 rows=500 width=7)",
            "  Hash Cond: ((e.a)::double precision = r.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on r  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # A varchar is relabelled text, which keeps its column's statistics (RP-411).
    "an in subquery relabelling its inner side keeps its statistics": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from e where b in (select b from s)",
        [
            "Hash Join  (cost=17.73..46.48 rows=1000 width=7)",
            "  Hash Cond: (e.b = (s.b)::text)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.60..17.60 rows=10 width=3)",
            "        ->  HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
            "              Group Key: (s.b)::text",
            "              ->  Seq Scan on s  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    "an in subquery over two varchar columns relabels both": (
        "RP-411:fixed",
        _COERCED,
        "explain select * from s where b in (select b from s s2)",
        [
            "Hash Join  (cost=17.73..46.48 rows=1000 width=5)",
            "  Hash Cond: ((s.b)::text = (s2.b)::text)",
            "  ->  Seq Scan on s  (cost=0.00..15.00 rows=1000 width=5)",
            "  ->  Hash  (cost=17.60..17.60 rows=10 width=3)",
            "        ->  HashAggregate  (cost=17.50..17.60 rows=10 width=3)",
            "              Group Key: (s2.b)::text",
            "              ->  Seq Scan on s s2  (cost=0.00..15.00 rows=1000 width=3)",
        ],
    ),
    # No statistics are kept of a numeric's values: the semi join is drawn
    # unpriced (RP-411).
    "an in subquery over a numeric column is a priced hash semi join": (
        "RP-411",
        _COERCED,
        "explain select * from e where a in (select a from n)",
        [
            "Hash Semi Join  (cost=27.50..51.38 rows=500 width=7)",
            "  Hash Cond: ((e.a)::numeric = n.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=5)",
            "        ->  Seq Scan on n  (cost=0.00..15.00 rows=1000 width=5)",
        ],
    ),
    # The unique-ified side as the outer one is not priced (RP-411).
    "an in subquery hashing its outer side under its aggregate": (
        "RP-411",
        _COERCED,
        "explain select * from f where a in (select a from e) and b = 'v1'",
        [
            "Hash Join  (cost=37.25..53.25 rows=50 width=11)",
            "  Hash Cond: ((e.a)::double precision = f.a)",
            "  ->  HashAggregate  (cost=17.50..27.50 rows=1000 width=4)",
            "        Group Key: (e.a)::double precision",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Hash  (cost=18.50..18.50 rows=100 width=11)",
            "        ->  Seq Scan on f  (cost=0.00..18.50 rows=100 width=11)",
            "              Filter: (b = 'v1'::text)",
        ],
    ),
    # Arithmetic over a float8 column is not a key expression here (RP-411).
    "an in subquery over float8 arithmetic is a hash join over its aggregate": (
        "RP-411",
        _COERCED,
        "explain select * from e where a in (select a + 1 from f)",
        [
            "Hash Join  (cost=41.00..65.56 rows=500 width=7)",
            "  Hash Cond: ((e.a)::double precision = (f.a + '1'::double precision))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=28.50..28.50 rows=1000 width=8)",
            "        ->  HashAggregate  (cost=18.50..28.50 rows=1000 width=8)",
            "              Group Key: (f.a + '1'::double precision)",
            "              ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    # An expression over a table of under 200 rows has its rows as its
    # distinct count, no default estimate (RP-1490, fixed).
    "a join on an expression over a small table": (
        "RP-1490",
        _COERCED,
        "explain select * from t join t t2 on t.a + 1 = t2.a",
        [
            "Hash Join  (cost=1.68..3.42 rows=30 width=8)",
            "  Hash Cond: ((t.a + 1) = t2.a)",
            "  ->  Seq Scan on t  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Hash  (cost=1.30..1.30 rows=30 width=4)",
            "        ->  Seq Scan on t t2  (cost=0.00..1.30 rows=30 width=4)",
        ],
    ),
    "a join hashing an expression over a small table": (
        "RP-1490",
        _COERCED,
        "explain select * from t join e on t.a + 1 = e.a",
        [
            "Hash Join  (cost=1.68..21.98 rows=30 width=11)",
            "  Hash Cond: (e.a = (t.a + 1))",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=1.30..1.30 rows=30 width=4)",
            "        ->  Seq Scan on t  (cost=0.00..1.30 rows=30 width=4)",
        ],
    ),
    "an in subquery coercing a small table's column": (
        "RP-1490",
        _COERCED,
        "explain select * from t where a in (select a from f)",
        [
            "Hash Semi Join  (cost=28.50..30.25 rows=30 width=4)",
            "  Hash Cond: ((t.a)::double precision = f.a)",
            "  ->  Seq Scan on t  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "an anti join on an expression over a small table": (
        "RP-1490",
        _COERCED,
        "explain select * from t left join e on t.a + 1 = e.a where e.a is null",
        [
            "Hash Anti Join  (cost=27.50..28.95 rows=1 width=11)",
            "  Hash Cond: ((t.a + 1) = e.a)",
            "  ->  Seq Scan on t  (cost=0.00..1.30 rows=30 width=4)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # A join's own `=` coercing a side prints its plan unpriced (RP-1491).
    "a join coercing a side to float8 is a priced hash join": (
        "RP-1491",
        _COERCED,
        "explain select e.* from e join f on e.a = f.a",
        [
            "Hash Join  (cost=28.50..58.50 rows=1000 width=7)",
            "  Hash Cond: ((e.a)::double precision = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "a left join coercing a side to float8 is a priced hash join": (
        "RP-1491",
        _COERCED,
        "explain select * from e left join f on e.a = f.a",
        [
            "Hash Left Join  (cost=28.50..58.50 rows=1000 width=18)",
            "  Hash Cond: ((e.a)::double precision = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=11)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=11)",
        ],
    ),
    "an anti join coercing a side to float8 is priced": (
        "RP-1491",
        _COERCED,
        "explain select e.* from e left join f on e.a = f.a where f.a is null",
        [
            "Hash Anti Join  (cost=28.50..52.38 rows=500 width=7)",
            "  Hash Cond: ((e.a)::double precision = f.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "a join relabelling a varchar is a priced hash join": (
        "RP-1491",
        _COERCED,
        "explain select * from s join e on s.b = e.b",
        [
            "Hash Join  (cost=27.50..1170.00 rows=100000 width=12)",
            "  Hash Cond: ((s.b)::text = e.b)",
            "  ->  Seq Scan on s  (cost=0.00..15.00 rows=1000 width=5)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # A join to a float8 primary key is unpriced (RP-1492).
    "a join to a float8 primary key is a priced hash join": (
        "RP-1492",
        _COERCED,
        "explain select * from f join fu on f.a = fu.a",
        [
            "Hash Join  (cost=28.50..47.14 rows=1000 width=22)",
            "  Hash Cond: (f.a = fu.a)",
            "  ->  Seq Scan on f  (cost=0.00..16.00 rows=1000 width=11)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=11)",
            "        ->  Seq Scan on fu  (cost=0.00..16.00 rows=1000 width=11)",
        ],
    ),
    "a join of a cast to a float8 primary key is a hash join": (
        "RP-1492",
        _COERCED,
        "explain select e.* from e join fu on e.a::float8 = fu.a",
        [
            "Hash Join  (cost=28.50..46.26 rows=1000 width=7)",
            "  Hash Cond: ((e.a)::double precision = fu.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on fu  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "a scan of a float8 primary key is priced": (
        "RP-1492",
        _COERCED,
        "explain select * from fu where a = 5",
        [
            "Index Scan using fu_pkey on fu  (cost=0.28..8.29 rows=1 width=11)",
            "  Index Cond: (a = '5'::double precision)",
        ],
    ),
    # Over a bigint inner column the semi join hashes on `int48eq`,
    # measured on 15.20 (RP-411).
    "an in subquery over a column of another integer type is a hash semi join": (
        "RP-411:fixed",
        _CROSS_TYPE,
        "explain select * from e where a in (select a from g)",
        [
            "Hash Semi Join  (cost=28.50..57.25 rows=1000 width=7)",
            "  Hash Cond: (e.a = g.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on g  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    "an exists over a unique column of another integer type is an inner join": (
        "RP-411:fixed",
        _CROSS_TYPE,
        "explain select * from g where exists (select 1 from k where k.a = g.a)",
        [
            "Hash Join  (cost=27.50..46.14 rows=1000 width=11)",
            "  Hash Cond: (g.a = k.a)",
            "  ->  Seq Scan on g  (cost=0.00..16.00 rows=1000 width=11)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "a not exists over a column of another integer type is a hash anti join": (
        "RP-411:fixed",
        _CROSS_TYPE,
        "explain select * from e where not exists (select 1 from g where g.a = e.a)",
        [
            "Hash Anti Join  (cost=28.50..47.25 rows=1 width=7)",
            "  Hash Cond: (e.a = g.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on g  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    # A join of two integer columns of different types is priced as one of
    # one type: `int48eq` is in the same hash family (RP-1307).
    "a join of an int4 column to an int8 column is a priced hash join": (
        "RP-1307",
        _CROSS_TYPE,
        "explain select e.* from e join g on e.a = g.a",
        [
            "Hash Join  (cost=27.50..57.25 rows=1000 width=7)",
            "  Hash Cond: (g.a = e.a)",
            "  ->  Seq Scan on g  (cost=0.00..16.00 rows=1000 width=8)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    "a join of an int4 column to a unique int8 column is a priced hash join": (
        "RP-1307",
        _CROSS_TYPE,
        "explain select e.* from e join h on e.a = h.a",
        [
            "Hash Join  (cost=28.50..46.14 rows=1000 width=7)",
            "  Hash Cond: (e.a = h.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=16.00..16.00 rows=1000 width=8)",
            "        ->  Seq Scan on h  (cost=0.00..16.00 rows=1000 width=8)",
        ],
    ),
    # `eqjoinsel` bounds a semi join's selectivity by its inner join's,
    # `Ssemi <= N2 * Sinner`: half for an expression key, bounded to 100
    # rows by the inner side's filter (RP-1308).
    "a semi join of an expression key is bounded by its inner join": (
        "RP-1308",
        _ANALYSED,
        "explain select * from e where a + 0 in (select a from e e2 where e2.b = 'v3')",
        [
            "Hash Semi Join  (cost=18.75..37.73 rows=100 width=7)",
            "  Hash Cond: ((e.a + 0) = e2.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=100 width=4)",
            "        ->  Seq Scan on e e2  (cost=0.00..17.50 rows=100 width=4)",
            "              Filter: (b = 'v3'::text)",
        ],
    ),
    # Planned as the inner join `reduce_unique_semijoins` makes of it.
    "an in subquery over a unique column is an inner join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where a in (select a from k)",
        [
            "Hash Join",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on k",
        ],
    ),
    "an exists subquery over a unique column is priced as an inner join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e where exists (select 1 from k where k.a = e.a)",
        [
            "Hash Join  (cost=27.50..45.14 rows=1000 width=7)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "an in subquery is a hash semi join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where a in (select a from s)",
        [
            "Hash Semi Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    "an exists subquery is a hash semi join": (
        "RP-411:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where exists (select 1 from s where s.a = e.a)",
        [
            "Hash Semi Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    # NOT is pushed through AND / OR onto the negator operators
    # (`negate_clause`; found while working RP-399).
    "a not over an or is the and of its negated arms": (
        "RP-412",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where not (a > 15 or b = 'v3')",
        ["Seq Scan on e", "  Filter: ((a <= 15) AND (b <> 'v3'::text))"],
    ),
    # With a NULL arm the negated arms' AND is constant false (found
    # while working RP-409).
    "a not over an or with a null arm is a false one-time filter": (
        "RP-412",
        _ANALYSED,
        "explain (costs off) select * from e where not (a > 1 or null)",
        ["Result", "  One-Time Filter: false"],
    ),
    "a not over a between is the or of its negators": (
        "RP-412",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e where not (a between 15 and 55)",
        ["Seq Scan on e", "  Filter: ((a < 15) OR (a > 55))"],
    ),
    # A LEFT join on an indexed key was a Hash Right Join; it is the Merge
    # Right Join reading the index in key order, its other side sorted,
    # the merge stopping at the other side's largest key
    # (`mergejoinscansel`, RP-401, fixed).
    "a left join on a primary key merges through its index": (
        "RP-401",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s left join k on s.a = k.a",
        [
            "Merge Right Join",
            "  Merge Cond: (k.a = s.a)",
            "  ->  Index Scan using k_pkey on k",
            "  ->  Sort",
            "        Sort Key: s.a",
            "        ->  Seq Scan on s",
        ],
    ),
    # Its costs, and the inner join's, with and without a filter on the
    # indexed side (RP-401, fixed).
    "a left join on a primary key merges through its index, priced": (
        "RP-401",
        _ANALYSED_THIRTY,
        "explain select * from s left join k on s.a = k.a",
        [
            "Merge Right Join  (cost=2.31..4.13 rows=30 width=27)",
            "  Merge Cond: (k.a = s.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            "  ->  Sort  (cost=2.04..2.11 rows=30 width=20)",
            "        Sort Key: s.a",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
        ],
    ),
    "an inner join on a primary key merges through its index": (
        "RP-401",
        _ANALYSED_THIRTY,
        "explain select * from s join k on s.a = k.a",
        [
            "Merge Join  (cost=2.31..4.13 rows=30 width=27)",
            "  Merge Cond: (k.a = s.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            "  ->  Sort  (cost=2.04..2.11 rows=30 width=20)",
            "        Sort Key: s.a",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
        ],
    ),
    "an inner join on a primary key merges through its filtered index": (
        "RP-401",
        _ANALYSED_THIRTY,
        "explain select * from s join k on s.a = k.a where k.b = 'v1'",
        [
            "Merge Join  (cost=2.31..3.86 rows=3 width=27)",
            "  Merge Cond: (k.a = s.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..45.77 rows=100 width=7)",
            "        Filter: (b = 'v1'::text)",
            "  ->  Sort  (cost=2.04..2.11 rows=30 width=20)",
            "        Sort Key: s.a",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
        ],
    ),
    # Two different constants equal to one column of a joined table made
    # the class contradictory: the column's relation is dummy, and so the
    # whole inner join, a bare false One-Time Filter (RP-400, fixed).
    "a join whose where equates a column to two constants": (
        "RP-400:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s join e on s.a < e.a where e.b = 'v1' and e.b = 'v2'",
        [
            "Result",
            "  One-Time Filter: false",
        ],
    ),
    # The same through aliases and a comma join, the second constant on the
    # left of its `=` (RP-400, fixed).
    "a comma join of aliases whose where equates a column to two constants": (
        "RP-400:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s x, e y where x.a < y.a and y.b = 'v1' and 'v2' = y.b",
        [
            "Result",
            "  One-Time Filter: false",
        ],
    ),
    # In a LEFT join's ON the class's `false` is a pseudoconstant gating the
    # nullable side's scan, which keeps the first constant (RP-400, fixed).
    "a left join's on equating its nullable column to two constants": (
        "RP-400:fixed",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from s left join e"
        " on s.a < e.a and e.b = 'v1' and e.b = 'v2'",
        [
            "Nested Loop Left Join",
            "  Join Filter: (s.a < e.a)",
            "  ->  Seq Scan on s",
            "  ->  Materialize",
            "        ->  Result",
            "              One-Time Filter: false",
            "              ->  Seq Scan on e",
            "                    Filter: (b = 'v1'::text)",
        ],
    ),
    # Split from RP-390 (as RP-403) and fixed: a Hash Join whose scans each have their
    # own Filter, one of them a range on the join key, counts each scan's
    # rows and Rows Removed by Filter as `ExecScan` does.
    "analyze of a hash join over two filtered scans": (
        "RP-403",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s join e on s.a = e.a where e.b = 'v1' and s.a > 5",
        [
            "Hash Join (actual rows=2 loops=1)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e (actual rows=100 loops=1)",
            "        Filter: (b = 'v1'::text)",
            "        Rows Removed by Filter: 900",
            "  ->  Hash (actual rows=25 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 10kB",
            "        ->  Seq Scan on s (actual rows=25 loops=1)",
            "              Filter: (a > 5)",
            "              Rows Removed by Filter: 5",
        ],
    ),
    "analyze of a hash join over a filtered hashed side": (
        "RP-403",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e e1 join e e2 on e1.a = e2.a where e1.b = 'v1'",
        [
            "Hash Join (actual rows=100 loops=1)",
            "  Hash Cond: (e2.a = e1.a)",
            "  ->  Seq Scan on e e2 (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=100 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 12kB",
            "        ->  Seq Scan on e e1 (actual rows=100 loops=1)",
            "              Filter: (b = 'v1'::text)",
            "              Rows Removed by Filter: 900",
        ],
    ),
    # A range on the join key restricts its scan and leaves the join
    # clause in place (`distribute_restrictinfo_to_rels`); only an
    # equality joins the key's equivalence class. The join was unpriced.
    "hash join over a range on each side's key": (
        "RP-403",
        _ANALYSED,
        "explain select * from e join e e2 on e.a = e2.a where e.a < 100 and e2.a > 50",
        [
            "Hash Join  (cost=18.74..40.74 rows=94 width=14)",
            "  Hash Cond: (e2.a = e.a)",
            "  ->  Seq Scan on e e2  (cost=0.00..17.50 rows=950 width=7)",
            "        Filter: (a > 50)",
            "  ->  Hash  (cost=17.50..17.50 rows=99 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=99 width=7)",
            "              Filter: (a < 100)",
        ],
    ),
    # A parameterized Nested Loop over a filtered outer scan: a comma
    # join's, whose WHERE also holds the join clause, and a JOIN's.
    "analyze of a parameterized nested loop over a filtered scan": (
        "RP-403",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select k.a from e, k where e.a < k.a and e.b = 'v1'",
        [
            "Nested Loop (actual rows=50400 loops=1)",
            "  ->  Seq Scan on e (actual rows=100 loops=1)",
            "        Filter: (b = 'v1'::text)",
            "        Rows Removed by Filter: 900",
            "  ->  Index Only Scan using k_pkey on k (actual rows=504 loops=100)",
            "        Index Cond: (a > e.a)",
            "        Heap Fetches: 50400",
        ],
    ),
    "analyze of a parameterized nested loop under a join's WHERE": (
        "RP-403",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select k.a from e join k on e.a < k.a where e.a > 990",
        [
            "Nested Loop (actual rows=45 loops=1)",
            "  ->  Seq Scan on e (actual rows=10 loops=1)",
            "        Filter: (a > 990)",
            "        Rows Removed by Filter: 990",
            "  ->  Index Only Scan using k_pkey on k (actual rows=4 loops=10)",
            "        Index Cond: (a > e.a)",
            "        Heap Fetches: 45",
        ],
    ),
    # A chain of three tables' Nested Loops: still unannotated below the
    # top join (RP-390's remainder).
    # Split from RP-390 and fixed: a chain of plain nested loops counts
    # each lower join's rows by running its filter over its pairs (only
    # the top join printed counts).
    "analyze of a nested loop of three relations": (
        "RP-389",
        _ANALYSED_INDEXED_SMALL,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from z join z z2 on z.a < z2.a join z z3 on z2.a < z3.a",
        [
            "Nested Loop (actual rows=1140 loops=1)",
            "  Join Filter: (z2.a < z3.a)",
            "  Rows Removed by Join Filter: 2660",
            "  ->  Nested Loop (actual rows=190 loops=1)",
            "        Join Filter: (z.a < z2.a)",
            "        Rows Removed by Join Filter: 210",
            "        ->  Seq Scan on z (actual rows=20 loops=1)",
            "        ->  Materialize (actual rows=20 loops=20)",
            "              ->  Seq Scan on z z2 (actual rows=20 loops=1)",
            "  ->  Materialize (actual rows=20 loops=190)",
            "        ->  Seq Scan on z z3 (actual rows=20 loops=1)",
        ],
    ),
    # Split from RP-390 and fixed: a chain's top join whose inner side is a
    # Memoize over a parameterized index scan counts the lower join's rows,
    # and the Memoize its cache, as the scan's outer rows (they printed
    # bare).
    "analyze of a nested loop of three relations into a memoized index": (
        "RP-389",
        _ANALYSED_INDEXED_SMALL,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from z join z z2 on z.a < z2.a join kz on z2.a < kz.a",
        [
            "Nested Loop (actual rows=3040 loops=1)",
            "  ->  Nested Loop (actual rows=190 loops=1)",
            "        Join Filter: (z.a < z2.a)",
            "        Rows Removed by Join Filter: 210",
            "        ->  Seq Scan on z (actual rows=20 loops=1)",
            "        ->  Materialize (actual rows=20 loops=20)",
            "              ->  Seq Scan on z z2 (actual rows=20 loops=1)",
            "  ->  Memoize (actual rows=16 loops=190)",
            "        Cache Key: z2.a",
            "        Cache Mode: binary",
            "        Hits: 171  Misses: 19  Evictions: 0  Overflows: 0  Memory Usage: 15kB",
            "        ->  Index Scan using kz_pkey on kz (actual rows=19 loops=19)",
            "              Index Cond: (a > z2.a)",
        ],
    ),
    # A chain whose lower join is a Hash Join: the top Nested Loop's outer
    # side prints bare here (RP-390's remainder).
    "analyze of a nested loop over a hash join": (
        "RP-390",
        _ANALYSED_INDEXED_SMALL,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from z join kz on z.a = kz.a join z z2 on z2.a < kz.a",
        [
            "Nested Loop (actual rows=190 loops=1)",
            "  Join Filter: (z2.a < kz.a)",
            "  Rows Removed by Join Filter: 210",
            "  ->  Hash Join (actual rows=20 loops=1)",
            "        Hash Cond: (z.a = kz.a)",
            "        ->  Seq Scan on z (actual rows=20 loops=1)",
            "        ->  Hash (actual rows=30 loops=1)",
            "              Buckets: 1024  Batches: 1  Memory Usage: 10kB",
            "              ->  Seq Scan on kz (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=20 loops=20)",
            "        ->  Seq Scan on z z2 (actual rows=20 loops=1)",
        ],
    ),
    # The same plan priced (RP-390), measured on a private PostgreSQL 15.20
    # cluster: the Hash Join wins its level over a Merge Join of two Sorts
    # (11.32 in total at the top) and a Nested Loop over a Materialize of kz
    # (18.40), so all three methods are weighed to choose it.
    "nested loop over a hash join": (
        "RP-390",
        _ANALYSED_INDEXED_SMALL,
        "explain select * from z join kz on z.a = kz.a join z z2 on z2.a < kz.a",
        [
            "Nested Loop  (cost=1.68..10.19 rows=133 width=18)",
            "  Join Filter: (z2.a < kz.a)",
            "  ->  Hash Join  (cost=1.68..2.94 rows=20 width=12)",
            "        Hash Cond: (z.a = kz.a)",
            "        ->  Seq Scan on z  (cost=0.00..1.20 rows=20 width=6)",
            "        ->  Hash  (cost=1.30..1.30 rows=30 width=6)",
            "              ->  Seq Scan on kz  (cost=0.00..1.30 rows=30 width=6)",
            "  ->  Materialize  (cost=0.00..1.30 rows=20 width=6)",
            "        ->  Seq Scan on z z2  (cost=0.00..1.20 rows=20 width=6)",
        ],
    ),
    # An index over a weakly correlated column (RP-926): a nested loop's
    # inner scan of it is priced a little high, more so the fewer the
    # loops. (Its wide range is `test_a_wide_range_over_a_weakly_correlated_index`.)
    "nested loop into a weakly correlated index": (
        "RP-926:fixed",
        _ANALYSED_INDEXED_SMALL,
        "explain select * from e join k2 on e.a < k2.y",
        [
            "Nested Loop  (cost=0.28..9483.50 rows=333333 width=15)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Index Scan using k2_y_idx on k2  (cost=0.28..6.14 rows=333 width=8)",
            "        Index Cond: (y > e.a)",
        ],
    ),
    "nested loop of few rows into a weakly correlated index": (
        "RP-926:fixed",
        _ANALYSED_INDEXED_SMALL,
        "explain select * from z join k2 on z.a < k2.y",
        [
            "Nested Loop  (cost=0.28..225.85 rows=6667 width=14)",
            "  ->  Seq Scan on z  (cost=0.00..1.20 rows=20 width=6)",
            "  ->  Index Scan using k2_y_idx on k2  (cost=0.28..7.90 rows=333 width=8)",
            "        Index Cond: (y > z.a)",
        ],
    ),
    # A chain of inequality joins under a LIMIT: the order the search
    # keeps, each join and Material priced (RP-919, fixed: it printed
    # unpriced). Measured on a private PostgreSQL 15.19 cluster.
    "a chain of inequality joins under a limit": (
        "RP-919:fixed",
        _ANALYSED_SMALL,
        "explain select e.a, e3.a, zs.a from e join e e3 on e.a < e3.a"
        " join zs on e3.a > zs.a limit 5",
        [
            "Limit  (cost=0.00..0.23 rows=5 width=12)",
            "  ->  Nested Loop  (cost=0.00..50178.62 rows=1111110 width=12)",
            "        Join Filter: (e.a < e3.a)",
            "        ->  Nested Loop  (cost=0.00..166.12 rows=3333 width=8)",
            "              Join Filter: (e3.a > zs.a)",
            "              ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=4)",
            "              ->  Materialize  (cost=0.00..1.15 rows=10 width=4)",
            "                    ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=4)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # The same chain under an OFFSET as well: PostgreSQL keeps the same
    # tree, the Limit's startup the OFFSET's share (RP-919, fixed: the
    # chain ran in its written order, unpriced). Measured on PostgreSQL
    # 15.19.
    "a chain of inequality joins under a limit and offset": (
        "RP-919:fixed",
        _ANALYSED_SMALL,
        "explain select e.a, e3.a, zs.a from e join e e3 on e.a < e3.a"
        " join zs on e3.a > zs.a limit 5 offset 2",
        [
            "Limit  (cost=0.09..0.32 rows=5 width=12)",
            "  ->  Nested Loop  (cost=0.00..50178.62 rows=1111110 width=12)",
            "        Join Filter: (e.a < e3.a)",
            "        ->  Nested Loop  (cost=0.00..166.12 rows=3333 width=8)",
            "              Join Filter: (e3.a > zs.a)",
            "              ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=4)",
            "              ->  Materialize  (cost=0.00..1.15 rows=10 width=4)",
            "                    ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=4)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # The same chain sorted: PostgreSQL keeps the same tree under a Sort,
    # bounded by the Limit (RP-919, fixed: the chain ran in its written
    # order, unpriced). Measured on PostgreSQL 15.19.
    "a chain of inequality joins under an order by": (
        "RP-919:fixed",
        _ANALYSED_SMALL,
        "explain select e.a, e3.a, zs.a from e join e e3 on e.a < e3.a"
        " join zs on e3.a > zs.a order by zs.a limit 5",
        [
            "Limit  (cost=68633.76..68633.78 rows=5 width=12)",
            "  ->  Sort  (cost=68633.76..71411.54 rows=1111110 width=12)",
            "        Sort Key: zs.a",
            "        ->  Nested Loop  (cost=0.00..50178.62 rows=1111110 width=12)",
            "              Join Filter: (e.a < e3.a)",
            "              ->  Nested Loop  (cost=0.00..166.12 rows=3333 width=8)",
            "                    Join Filter: (e3.a > zs.a)",
            "                    ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=4)",
            "                    ->  Materialize  (cost=0.00..1.15 rows=10 width=4)",
            "                          ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=4)",
            "              ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "                    ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Four tables under a LIMIT: PostgreSQL keeps a bushy tree, the
    # Materialize of one join the inner of another (RP-919, fixed: the
    # chain ran in its written order, unpriced). Measured on PostgreSQL
    # 15.19.
    "a bushy chain of inequality joins under a limit": (
        "RP-919:fixed",
        _ANALYSED_SMALL,
        "explain select e.a, e3.a, zs.a, e4.a from e join e e3 on e.a < e3.a"
        " join zs on e3.a > zs.a join e e4 on e4.a < zs.a limit 5",
        [
            "Limit  (cost=0.00..0.23 rows=5 width=16)",
            "  ->  Nested Loop  (cost=0.00..16680190.29 rows=370370000 width=16)",
            "        Join Filter: (e3.a > zs.a)",
            "        ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=8)",
            "              Join Filter: (e.a < e3.a)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "              ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "                    ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Materialize  (cost=0.00..182.79 rows=3333 width=8)",
            "              ->  Nested Loop  (cost=0.00..166.12 rows=3333 width=8)",
            "                    Join Filter: (e4.a < zs.a)",
            "                    ->  Seq Scan on e e4  (cost=0.00..15.00 rows=1000 width=4)",
            "                    ->  Materialize  (cost=0.00..1.15 rows=10 width=4)",
            "                          ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=4)",
        ],
    ),
    # The bushy chain with a second clause in the last ON, `e4.a > e.a`:
    # PostgreSQL places each clause, not each ON, on the lowest join
    # holding its tables, so `e4.a < zs.a` stays on `e4 join zs` and
    # `e4.a > e.a` joins `e3.a > zs.a` on the top (RP-919, fixed: the ON
    # moved whole, the tree was refused, and the chain ran in its written
    # order, unpriced). Measured on PostgreSQL 15.19.
    "a bushy chain whose last ON splits across two joins": (
        "RP-919:fixed",
        _ANALYSED_SMALL,
        "explain select e.a, e3.a, zs.a, e4.a from e join e e3 on e.a < e3.a"
        " join zs on e3.a > zs.a join e e4 on e4.a < zs.a and e4.a > e.a limit 5",
        [
            "Limit  (cost=0.00..0.79 rows=5 width=16)",
            "  ->  Nested Loop  (cost=0.00..19457687.52 rows=123456667 width=16)",
            "        Join Filter: ((e4.a > e.a) AND (e3.a > zs.a))",
            "        ->  Nested Loop  (cost=0.00..15032.50 rows=333333 width=8)",
            "              Join Filter: (e.a < e3.a)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "              ->  Materialize  (cost=0.00..20.00 rows=1000 width=4)",
            "                    ->  Seq Scan on e e3  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Materialize  (cost=0.00..182.79 rows=3333 width=8)",
            "              ->  Nested Loop  (cost=0.00..166.12 rows=3333 width=8)",
            "                    Join Filter: (e4.a < zs.a)",
            "                    ->  Seq Scan on e e4  (cost=0.00..15.00 rows=1000 width=4)",
            "                    ->  Materialize  (cost=0.00..1.15 rows=10 width=4)",
            "                          ->  Seq Scan on zs  (cost=0.00..1.10 rows=10 width=4)",
        ],
    ),
    # Split from RP-390 and fixed: a LEFT join filter over a char(n) column
    # reads the column blank-padded, so its pairs are counted and the
    # children annotated (they printed bare).
    "analyze of a left nested loop over a char(n) join filter": (
        "RP-389",
        _ANALYSED_THIRTY
        + [
            "create table cc (a int, b char(4))",
            "insert into cc select g, 'v' || (g % 10) from generate_series(1, 30) g",
            "analyze cc",
        ],
        "explain (analyze, costs off, timing off, summary off)"
        " select * from cc left join s on cc.b < s.c",
        [
            "Nested Loop Left Join (actual rows=900 loops=1)",
            "  Join Filter: ((cc.b)::text < s.c)",
            "  ->  Seq Scan on cc (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=30 loops=30)",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    # A scan Filter that is an expression or a LIKE: `scalarineqsel`'s
    # default 1/3 for an expression, `patternsel`'s prefix selectivity
    # for `c like 'x%'`. The scan printed zeros (found while working
    # RP-403; fixed by RP-404).
    "estimate of a scan filtered by an expression": (
        "RP-404",
        _ANALYSED,
        "explain select * from e where a + 1 > 996",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "  Filter: ((a + 1) > 996)",
        ],
    ),
    "estimate of a scan filtered by a LIKE prefix": (
        "RP-404",
        _ANALYSED_THIRTY,
        "explain select * from s where c like 'x%'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=30 width=20)",
            "  Filter: (c ~~ 'x%'::text)",
        ],
    ),
    # Comparisons of an expression with a constant, which have no statistics,
    # and LIKE / ILIKE and text ranges read from a text column's statistics
    # (`patternsel`, `convert_string_to_scalar`), measured on a private 15.19
    # cluster in the C locale (fixed by RP-404).
    "estimate of an equality to an expression": (
        "RP-404",
        _ANALYSED,
        "explain select * from e where a + 1 = 5",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=5 width=7)",
            "  Filter: ((a + 1) = 5)",
        ],
    ),
    "estimate of an expression not equal to a constant": (
        "RP-404",
        _ANALYSED,
        "explain select * from e where a * 2 <> 10",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=995 width=7)",
            "  Filter: ((a * 2) <> 10)",
        ],
    ),
    "estimate of two bounds on one expression": (
        "RP-404",
        _ANALYSED,
        "explain select * from e where a + 1 < 10 and a + 1 > 5",
        [
            "Seq Scan on e  (cost=0.00..25.00 rows=5 width=7)",
            "  Filter: (((a + 1) < 10) AND ((a + 1) > 5))",
        ],
    ),
    "estimate of a constant compared with an expression": (
        "RP-404",
        _ANALYSED,
        "explain select * from e where 996 < a + 1",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "  Filter: (996 < (a + 1))",
        ],
    ),
    "estimate of an expression over a table never analysed": (
        "RP-404",
        _ANALYSED_STRINGS,
        "explain select * from zu where a + 1 > 5",
        [
            "Seq Scan on zu  (cost=0.00..29.05 rows=423 width=36)",
            "  Filter: ((a + 1) > 5)",
        ],
    ),
    "estimate of a LIKE with a longer prefix": (
        "RP-404",
        _ANALYSED_THIRTY,
        "explain select * from s where c like 'xxx%'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=29 width=20)",
            "  Filter: (c ~~ 'xxx%'::text)",
        ],
    ),
    "estimate of a LIKE with no fixed prefix": (
        "RP-404",
        _ANALYSED_THIRTY,
        "explain select * from s where c like '%x'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=13 width=20)",
            "  Filter: (c ~~ '%x'::text)",
        ],
    ),
    "estimate of a NOT LIKE": (
        "RP-404",
        _ANALYSED_THIRTY,
        "explain select * from s where c not like 'x%'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=1 width=20)",
            "  Filter: (c !~~ 'x%'::text)",
        ],
    ),
    "estimate of a LIKE with no wildcard": (
        "RP-404",
        _ANALYSED_THIRTY,
        "explain select * from s where c like 'xxxxx'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=1 width=20)",
            "  Filter: (c ~~ 'xxxxx'::text)",
        ],
    ),
    "estimate of an ILIKE": (
        "RP-404",
        _ANALYSED_THIRTY,
        "explain select * from s where c ilike 'X%'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=30 width=20)",
            "  Filter: (c ~~* 'X%'::text)",
        ],
    ),
    "estimate of a range over a text histogram": (
        "RP-404",
        _ANALYSED_THIRTY,
        "explain select * from s where c > 'xxxx'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=27 width=20)",
            "  Filter: (c > 'xxxx'::text)",
        ],
    ),
    "estimate of a LIKE over most common values": (
        "RP-404",
        _ANALYSED,
        "explain select * from e where b like 'v1%'",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=100 width=7)",
            "  Filter: (b ~~ 'v1%'::text)",
        ],
    ),
    "estimate of a NOT LIKE over most common values": (
        "RP-404",
        _ANALYSED,
        "explain select * from e where b not like 'v1'",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=900 width=7)",
            "  Filter: (b !~~ 'v1'::text)",
        ],
    ),
    "estimate of a LIKE over a hundred-entry histogram": (
        "RP-404",
        _ANALYSED_STRINGS,
        "explain select * from w where c like 'w01%'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=101 width=10)",
            "  Filter: (c ~~ 'w01%'::text)",
        ],
    ),
    "estimate of a NOT LIKE over a hundred-entry histogram": (
        "RP-404",
        _ANALYSED_STRINGS,
        "explain select * from w where c not like 'w01%'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=899 width=10)",
            "  Filter: (c !~~ 'w01%'::text)",
        ],
    ),
    "estimate of a range inside a text histogram's bins": (
        "RP-404",
        _ANALYSED_STRINGS,
        "explain select * from w where c > 'w0500'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=500 width=10)",
            "  Filter: (c > 'w0500'::text)",
        ],
    ),
    "estimate of an ILIKE whose prefix stops at a letter": (
        "RP-404",
        _ANALYSED_STRINGS,
        "explain select * from m where c ilike 'a%'",
        [
            "Seq Scan on m  (cost=0.00..1.62 rows=25 width=8)",
            "  Filter: (c ~~* 'a%'::text)",
        ],
    ),
    "estimate of a range over mixed-case text": (
        "RP-404",
        _ANALYSED_STRINGS,
        "explain select * from m where c > 'M'",
        [
            "Seq Scan on m  (cost=0.00..1.62 rows=28 width=8)",
            "  Filter: (c > 'M'::text)",
        ],
    ),
    # What RP-404 left: a function call's cost (`procost`), a pattern over an
    # expression (no statistics: `DEFAULT_MATCH_SEL`), a LIKE over a table
    # never analysed, the regex operators (`regex_fixed_prefix`) and a join
    # over such a scan, each printed with no estimate (found while working
    # RP-404).
    "estimate of a function call compared with a constant": (
        "RP-423:fixed",
        _ANALYSED,
        "explain select * from e where abs(a) > 5",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "  Filter: (abs(a) > 5)",
        ],
    ),
    # A call whose result type differs from its argument's: the overload
    # its argument selects (measured on 15.19).
    "estimate of a call of another result type compared with a constant": (
        "RP-423:fixed",
        _ANALYSED,
        "explain select * from e where length(b) > 2",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "  Filter: (length(b) > 2)",
        ],
    ),
    # `eval_const_expressions` folds an immutable call over constants.
    "a call over constants in a where is folded": (
        "RP-1021",
        _ANALYSED,
        "explain select * from e where abs(-3) < a",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=997 width=7)",
            "  Filter: (3 < a)",
        ],
    ),
    "estimate of a LIKE over an expression": (
        "RP-423:fixed",
        _ANALYSED,
        "explain select * from e where lower(b) like 'v%'",
        [
            "Seq Scan on e  (cost=0.00..20.00 rows=5 width=7)",
            "  Filter: (lower(b) ~~ 'v%'::text)",
        ],
    ),
    "estimate of a LIKE over a table never analysed": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from zu where c like 'x%'",
        [
            "Seq Scan on zu  (cost=0.00..25.88 rows=6 width=36)",
            "  Filter: (c ~~ 'x%'::text)",
        ],
    ),
    "estimate of a join over a scan filtered by a LIKE": (
        "RP-423:fixed",
        _ANALYSED_THIRTY,
        "explain select * from e join s on s.a = e.a where s.c like 'xxx%'",
        [
            "Hash Join  (cost=1.74..20.78 rows=29 width=27)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=1.38..1.38 rows=29 width=20)",
            "        ->  Seq Scan on s  (cost=0.00..1.38 rows=29 width=20)",
            "              Filter: (c ~~ 'xxx%'::text)",
        ],
    ),
    # The same two shapes with a regex match, whose estimate RP-354 built:
    # still zeros (found while working RP-354).
    "estimate of a regex match over a table never analysed": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from zu where c ~ 'ab'",
        [
            "Seq Scan on zu  (cost=0.00..25.88 rows=254 width=36)",
            "  Filter: (c ~ 'ab'::text)",
        ],
    ),
    "estimate of a join over a scan filtered by a regex match": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from e join w on e.a = w.a where w.c ~ '^w00'",
        [
            "Hash Join  (cost=19.64..39.30 rows=91 width=17)",
            "  Hash Cond: (e.a = w.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=18.50..18.50 rows=91 width=10)",
            "        ->  Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "              Filter: (c ~ '^w00'::text)",
        ],
    ),
    # A join's WHERE patterns reach its sides' scans (`explain_join_patterns`)
    # with the table's alias, an unqualified column, an ILIKE and a NOT LIKE
    # (RP-423).
    "estimate of an aliased join over a scan filtered by an ilike": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from e x join w y on x.a = y.a where c ilike 'W01%'",
        [
            "Hash Join  (cost=19.76..39.52 rows=101 width=17)",
            "  Hash Cond: (x.a = y.a)",
            "  ->  Seq Scan on e x  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=18.50..18.50 rows=101 width=10)",
            "        ->  Seq Scan on w y  (cost=0.00..18.50 rows=101 width=10)",
            "              Filter: (c ~~* 'W01%'::text)",
        ],
    ),
    # A comparison of an expression with a constant pushed to a join's side
    # is that scan's residual, priced as a lone scan's (RP-423).
    "estimate of a join over a scan filtered by an arithmetic comparison": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from e join w on e.a = w.a where e.a + 1 > 996",
        [
            "Hash Join  (cost=24.16..47.24 rows=333 width=17)",
            "  Hash Cond: (w.a = e.a)",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=10)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "              Filter: ((a + 1) > 996)",
        ],
    ),
    "estimate of a join over two scans each filtered by an arithmetic comparison": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from e join w on e.a = w.a where e.a + 1 > 996 and w.a * 2 < 1500",
        [
            "Hash Join  (cost=24.16..47.52 rows=111 width=17)",
            "  Hash Cond: (w.a = e.a)",
            "  ->  Seq Scan on w  (cost=0.00..21.00 rows=333 width=10)",
            "        Filter: ((a * 2) < 1500)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=7)",
            "              Filter: ((a + 1) > 996)",
        ],
    ),
    "estimate of a join over a scan filtered by a range and an arithmetic comparison": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from e join w on e.a = w.a where e.a + 1 > 996 and e.a < 999",
        [
            "Hash Join  (cost=26.66..49.74 rows=333 width=17)",
            "  Hash Cond: (w.a = e.a)",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=10)",
            "  ->  Hash  (cost=22.50..22.50 rows=333 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..22.50 rows=333 width=7)",
            "              Filter: ((a < 999) AND ((a + 1) > 996))",
        ],
    ),
    # Fixed: a comma join's WHERE holds the join clause beside the
    # expression comparison, re-checked above the join as one residual,
    # and the scan carried the column only the comparison reads.
    "estimate of a comma join over a scan filtered by a call": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select e.a from e, w where e.a = w.a and length(e.b) > 2",
        [
            "Hash Join  (cost=24.16..47.24 rows=333 width=4)",
            "  Hash Cond: (w.a = e.a)",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=4)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=4)",
            "              Filter: (length(b) > 2)",
        ],
    ),
    "estimate of a comma join over a scan filtered by an arithmetic comparison": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select e.a from e, w where e.a = w.a and e.a + 1 > 996",
        [
            "Hash Join  (cost=24.16..47.24 rows=333 width=4)",
            "  Hash Cond: (w.a = e.a)",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=4)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=4)",
            "              Filter: ((a + 1) > 996)",
        ],
    ),
    "an inner join's scan carries no column only its expression filter reads": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select e.a from e join w on e.a = w.a where length(e.b) > 2",
        [
            "Hash Join  (cost=24.16..47.24 rows=333 width=4)",
            "  Hash Cond: (w.a = e.a)",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=4)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=4)",
            "              Filter: (length(b) > 2)",
        ],
    ),
    # Fixed in part of RP-423: a LEFT join whose WHERE filters its
    # preserved side by an expression was printed with zeros; it is
    # PostgreSQL's Hash Right Join over that filtered scan.
    "estimate of a left join over a preserved scan filtered by a call": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select e.a from e left join w on e.a = w.a where length(e.b) > 2",
        [
            "Hash Right Join  (cost=24.16..47.24 rows=333 width=4)",
            "  Hash Cond: (w.a = e.a)",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=4)",
            "  ->  Hash  (cost=20.00..20.00 rows=333 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..20.00 rows=333 width=4)",
            "              Filter: (length(b) > 2)",
        ],
    ),
    # Fixed with RP-423: a WHERE expression over both tables of an ON join
    # is its Join Filter, which this server printed with zeros.
    "estimate of a join filtered by an expression over both tables": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select e.a from e join w on e.a = w.a where e.a + w.a > 996",
        [
            "Hash Join  (cost=27.50..62.25 rows=333 width=4)",
            "  Hash Cond: (w.a = e.a)",
            "  Join Filter: ((e.a + w.a) > 996)",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=4)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    "estimate of a join filtered by an expression comparison over both tables": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select e.a from e join w on e.a = w.a where e.a < w.a + 5",
        [
            "Hash Join  (cost=27.50..62.25 rows=333 width=4)",
            "  Hash Cond: (w.a = e.a)",
            "  Join Filter: (e.a < (w.a + 5))",
            "  ->  Seq Scan on w  (cost=0.00..16.00 rows=1000 width=4)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
        ],
    ),
    # Part of RP-423, fixed: a regex with a back reference, whose prefix
    # walk was not modelled, printed zeros. The walk reads `\1` as a copy
    # of the group, as the regex compiler does (prefix `ww`).
    "estimate of a regex match with a back reference": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(w)\\1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '^(w)\\1'::text)",
        ],
    ),
    # Part of RP-423, fixed: a capturing group repeated with `+` is `x*x`
    # (`parseqatom`), whose prefix is the group's first character ...
    "estimate of a regex match with a repeated group": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(w0)+1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=101 width=10)",
            "  Filter: (c ~ '^(w0)+1'::text)",
        ],
    ),
    # ... and a non-capturing one's, one whole copy of the group.
    "estimate of a regex match with a repeated non-capturing group": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(?:w0)+1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=101 width=10)",
            "  Filter: (c ~ '^(?:w0)+1'::text)",
        ],
    ),
    # Fixed: a group repeated `{m,}` with m of 2 or more printed zeros; its
    # prefix is one whole copy of the group (`repeat`'s `x{m-1,}x`).
    "estimate of a regex match with a group repeated twice or more": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(w0){2,}1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '^(w0){2,}1'::text)",
        ],
    ),
    # Fixed: a group repeated within a bounded range printed zeros; it
    # fixes no character of the prefix.
    "estimate of a regex match with a group repeated within a bounded range": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(w0){1,2}1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=101 width=10)",
            "  Filter: (c ~ '^(w0){1,2}1'::text)",
        ],
    ),
    # Fixed in RP-423: an anchor inside a group, no character before it,
    # printed zeros.
    "estimate of a regex match with an anchor inside a group": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(?:^w0)1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=101 width=10)",
            "  Filter: (c ~ '^(?:^w0)1'::text)",
        ],
    ),
    # Fixed with RP-423: an anchor in one branch of a group printed zeros.
    "estimate of a regex match with an anchor in a branch": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(?:w|^x)0'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1000 width=10)",
            "  Filter: (c ~ '^(?:w|^x)0'::text)",
        ],
    ),
    # Still open: a `^` after a character cannot match, which PostgreSQL's
    # NFA optimisation sees; here the scan prints zeros.
    # Fixed under RP-423: a `^` a character precedes in one branch of a
    # group was pruned as dead, as `regc_nfa.c`'s optimisation prunes it,
    # leaving the other branch's prefix (`w00`); the scan printed zeros.
    "estimate of a regex match with a dead anchor in a branch": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^w(?:^x|0)0'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "  Filter: (c ~ '^w(?:^x|0)0'::text)",
        ],
    ),
    # Fixed under RP-423: a regex with embedded options (`(?x)` expanded
    # syntax) is estimated by its compiled prefix (`w00`); the scan printed
    # zeros.
    "estimate of a regex match with embedded options": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '(?x)^w 0 0'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "  Filter: (c ~ '(?x)^w 0 0'::text)",
        ],
    ),
    # Fixed under RP-423: a literal regex (`(?q)`) has no anchor, and
    # matches no histogram entry; the scan printed zeros (15.20).
    "estimate of a literal regex": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '(?q)^w00'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '(?q)^w00'::text)",
        ],
    ),
    # Fixed under RP-423: a BRE's `+` is a character, so `w0+` is all of
    # its prefix; the scan printed zeros (15.20).
    "estimate of a basic regex": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '(?b)^w0+'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '(?b)^w0+'::text)",
        ],
    ),
    # Fixed under RP-423: a `^` nothing precedes inside an optional group
    # left the regex no prefix (15.20), `pre`'s BOS arcs reaching two states
    # of the NFA `regcomp` builds; the scan printed zeros.
    "estimate of a regex match with an anchor in an optional group": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(?:^w0)?1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=101 width=10)",
            "  Filter: (c ~ '^(?:^w0)?1'::text)",
        ],
    ),
    # Fixed under RP-423: so did one in an optional group nothing anchors,
    # and one in a starred group (15.20).
    "estimate of an unanchored regex with an anchor in an optional group": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '(?:^w)?0'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1000 width=10)",
            "  Filter: (c ~ '(?:^w)?0'::text)",
        ],
    ),
    "estimate of a regex match with an anchor in a starred group": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(^w)*0'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1000 width=10)",
            "  Filter: (c ~ '^(^w)*0'::text)",
        ],
    ),
    # Fixed under RP-423: a lookahead of one character is an AHEAD arc of
    # its color, which the prefix walk reads through (15.20).
    "estimate of a regex match with a lookahead of one character": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^w(?=0)0'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1000 width=10)",
            "  Filter: (c ~ '^w(?=0)0'::text)",
        ],
    ),
    # Fixed under RP-423: `\A`, a `$` inside the regex, and a back
    # reference to an optional group are read from the NFA (15.20).
    "estimate of a regex match anchored by a string-start escape": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '\\Aw00'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "  Filter: (c ~ '\\Aw00'::text)",
        ],
    ),
    "estimate of a regex match with an end anchor in a branch": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^w0(?:$|0)1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=10 width=10)",
            "  Filter: (c ~ '^w0(?:$|0)1'::text)",
        ],
    ),
    "estimate of a regex match with a back reference to an optional group": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^(w)?\\1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '^(w)?\\1'::text)",
        ],
    ),
    # Fixed under RP-423, with the colormap ported (15.20); each printed
    # zeros. A lookahead of a set of characters is AHEAD arcs of each of its
    # colors.
    "estimate of a regex match with a lookahead of a set": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^w(?=[0-9])00'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "  Filter: (c ~ '^w(?=[0-9])00'::text)",
        ],
    ),
    # Fixed under RP-423: a negative lookahead is AHEAD arcs of every other color and an
    # end anchor.
    "estimate of a regex match with a negative lookahead": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        r"explain select * from w where c ~ '^w(?!x)00'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "  Filter: (c ~ '^w(?!x)00'::text)",
        ],
    ),
    # Fixed under RP-423: so is a negative lookbehind, of BEHIND arcs.
    "estimate of a regex match with a negative lookbehind of a set": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        r"explain select * from w where c ~ '^w[0-9](?<![1-9])00'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '^w[0-9](?<![1-9])00'::text)",
        ],
    ),
    # Fixed under RP-423: a word boundary is lookarounds over the word characters' colors;
    # the histogram's entries are matched with it too.
    "estimate of a regex match with a word boundary": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        r"explain select * from w where c ~ '^w0\y'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '^w0\\y'::text)",
        ],
    ),
    # Fixed under RP-423: and it alone is no prefix.
    "estimate of a regex match with a word start": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        r"explain select * from w where c ~ '\mw00'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "  Filter: (c ~ '\\mw00'::text)",
        ],
    ),
    # Fixed under RP-423: a loop of constraints is broken (`breakconstraintloop`).
    "estimate of a regex match with a loop of constraints": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        r"explain select * from w where c ~ '^(?:\y|(?=w))*w00'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=91 width=10)",
            "  Filter: (c ~ '^(?:\\y|(?=w))*w00'::text)",
        ],
    ),
    # Still open: `ts_rewrite(tsquery, text)` costs 100 a row and its three
    # argument form 1, and a tsquery expression is not priced at all (15.20,
    # here zeros).
    "estimate of a call whose overloads differ in cost": (
        "RP-423",
        _ANALYSED_STRINGS,
        r"explain select * from w where numnode(ts_rewrite(c::tsquery, 'select 1')) = 1",
        [
            "Seq Scan on w  (cost=0.00..276.00 rows=5 width=10)",
            "  Filter: (numnode(ts_rewrite((c)::tsquery, 'select 1'::text)) = 1)",
        ],
    ),
    # Fixed under RP-423: a `^` every path meets after a character made
    # the regex `REG_UIMPOSSIBLE`, no prefix; the scan printed zeros.
    "estimate of a regex match with an anchor after a character": (
        "RP-423:fixed",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ '^w(?:^0)1'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=1 width=10)",
            "  Filter: (c ~ '^w(?:^0)1'::text)",
        ],
    ),
    # Still open: a LIKE's ESCAPE is a `like_escape` call PostgreSQL folds
    # into the pattern constant, which `patternsel` then estimates.
    "a like with an escape clause is a folded pattern": (
        "RP-915",
        _ANALYSED,
        "explain select * from e where b like 'v1!%' escape '!'",
        [
            "Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "  Filter: (b ~~ 'v1\\%'::text)",
        ],
    ),
    # Split from RP-423 and fixed with RP-354: a regex match's scan
    # printed zeros.
    "estimate of an anchored regex match": (
        "RP-354",
        _ANALYSED_THIRTY,
        "explain select * from s where c ~ '^xx'",
        [
            "Seq Scan on s  (cost=0.00..1.38 rows=30 width=20)",
            "  Filter: (c ~ '^xx'::text)",
        ],
    ),
    "estimate of an unanchored regex match": (
        "RP-354",
        _ANALYSED_STRINGS,
        "explain select * from w where c ~ 'w01'",
        [
            "Seq Scan on w  (cost=0.00..18.50 rows=101 width=10)",
            "  Filter: (c ~ 'w01'::text)",
        ],
    ),
    # A join's scan whose WHERE conjunct is an expression printed a
    # `Filter: (...)` line above its real one (found while working RP-403).
    "a join's scan filtered by an expression": (
        "RP-405",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e left join s on s.a = e.a where e.a + 1 > 996",
        [
            "Hash Left Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "        Filter: ((a + 1) > 996)",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    # The same below an inner join, and for an ON conjunct over the
    # nullable side, which printed the placeholder too.
    "an inner join's scan filtered by an expression": (
        "RP-405",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e join s on s.a = e.a and e.a + 1 > 996",
        [
            "Hash Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "        Filter: ((a + 1) > 996)",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    # A WHERE over an expression of the nullable side reduces the LEFT join
    # (`find_nonnullable_rels` descends into a strict operator), and its
    # conjunct filters that side's scan. The plan reduced it while EXPLAIN
    # kept the conjunct in the join's `Join Filter`, the scan printing only
    # `Filter: (...)`.
    "a left join reduced by a where over an expression": (
        "RP-405",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e left join s on s.a = e.a where s.a * 2 > 4",
        [
            "Hash Join",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Seq Scan on e",
            "  ->  Hash",
            "        ->  Seq Scan on s",
            "              Filter: ((a * 2) > 4)",
        ],
    ),
    # An integer literal coerced to numeric for its operator is folded to
    # a typed literal (`eval_const_expressions`) before the Filter is
    # printed; here the coercion prints unfolded (found while working
    # RP-405).
    # A constant coerced to double precision is folded in float8out's
    # form (measured on PostgreSQL 15.19, RP-407).
    "a constant coerced to double precision is folded": (
        "RP-407",
        ["create table fr (r real, f float8, i int, n numeric)"],
        "explain (costs off) select * from fr where f > 0.00001 and r > 1e20",
        [
            "Seq Scan on fr",
            "  Filter: ((f > '1e-05'::double precision) AND (r > '1e+20'::double precision))",
        ],
    ),
    # An expression equal to a constant is an equivalence class's, placed
    # after the other quals.
    "a coerced column equal to a folded constant": (
        "RP-407",
        _ANALYSED,
        "explain (costs off) select * from e where a::numeric = 4 and b <> 'v'",
        [
            "Seq Scan on e",
            "  Filter: ((b <> 'v'::text) AND ((a)::numeric = '4'::numeric))",
        ],
    ),
    # `negate_clause` over a NOT BETWEEN, an IN list and a regex match,
    # and the AND that comes out flattened into the scan's quals (measured
    # on PostgreSQL 15.19, RP-412).
    "a not over a not between is its two comparisons": (
        "RP-412",
        _ANALYSED,
        "explain (costs off) select * from e"
        " where not (b ilike 'x%') and not (a not between 1 and 5)",
        [
            "Seq Scan on e",
            "  Filter: ((b !~~* 'x%'::text) AND (a >= 1) AND (a <= 5))",
        ],
    ),
    "a not over an in list is its negator over all": (
        "RP-412",
        _ANALYSED,
        "explain (costs off) select * from e where not (a in (1,2))",
        ["Seq Scan on e", "  Filter: (a <> ALL ('{1,2}'::integer[]))"],
    ),
    "a not over an and of a regex and a null test": (
        "RP-412",
        _ANALYSED,
        "explain (costs off) select * from e where not (b ~ 'x' and a is null)",
        ["Seq Scan on e", "  Filter: ((b !~ 'x'::text) OR (a IS NOT NULL))"],
    ),
    "a not over an or is two index conditions": (
        "RP-412",
        _ANALYSED,
        "explain (costs off) select * from k where not (a > 5 or a < 3)",
        ["Index Scan using k_pkey on k", "  Index Cond: ((a <= 5) AND (a >= 3))"],
    ),
    # More of `eval_const_expressions` over a COALESCE and a LIKE's
    # ESCAPE, measured on PostgreSQL 15.19 (RP-421, RP-915).
    "a coalesce ends at its first non-null constant": (
        "RP-421",
        _ANALYSED,
        "explain (costs off) select * from e where coalesce(a, 2, b::int) = 1",
        ["Seq Scan on e", "  Filter: (COALESCE(a, 2) = 1)"],
    ),
    "a coalesce of only nulls is a false one-time filter": (
        "RP-421",
        _ANALYSED,
        "explain (costs off) select * from e where coalesce(null::int, null) = 1",
        ["Result", "  One-Time Filter: false"],
    ),
    "a like with an empty escape doubles its backslashes": (
        "RP-915",
        _ANALYSED,
        "explain (costs off) select * from e where b like 'a\\\\b' escape ''",
        ["Seq Scan on e", "  Filter: (b ~~ 'a\\\\\\\\b'::text)"],
    ),
    "a join scan's like with an escape clause is a folded pattern": (
        "RP-915",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e join s on e.b like 'v1!%' escape '!' and s.a < e.a",
        [
            "Nested Loop",
            "  Join Filter: (s.a < e.a)",
            "  ->  Seq Scan on e",
            "        Filter: (b ~~ 'v1\\%'::text)",
            "  ->  Seq Scan on s",
        ],
    ),
    "a scan filter's coerced constant is folded": (
        "RP-407",
        _ANALYSED,
        "explain (costs off) select * from e where a::numeric > 4",
        [
            "Seq Scan on e",
            "  Filter: ((a)::numeric > '4'::numeric)",
        ],
    ),
    # A scan's Filter lists its conjuncts cheapest first
    # (`order_qual_clauses`): the operator over a column before the one
    # over an expression. Here they keep the WHERE's order (found while
    # working RP-402).
    # A coercion of a column that is a call costs an operator: a cast to
    # numeric one, an integer's cast to text (`CoerceViaIO`) two
    # (`cost_qual_eval`; measured on PostgreSQL 15.19, RP-406).
    "a scan filter's coerced column after a cheaper conjunct": (
        "RP-406",
        _ANALYSED,
        "explain (costs off) select * from e where a between 1 and 5.5 and b <> 'v3'",
        [
            "Seq Scan on e",
            "  Filter: ((a >= 1) AND (b <> 'v3'::text) AND ((a)::numeric <= 5.5))",
        ],
    ),
    "a scan filter's column cast to text after a cheaper conjunct": (
        "RP-406",
        _ANALYSED,
        "explain (costs off) select * from e where a::text > '5' and b <> 'v1'",
        [
            "Seq Scan on e",
            "  Filter: ((b <> 'v1'::text) AND ((a)::text > '5'::text))",
        ],
    ),
    "a join's scan filter's column cast to text after a cheaper conjunct": (
        "RP-406",
        _ANALYSED_THIRTY,
        "explain (costs off) select * from e x join s on s.a = x.a"
        " where x.a::text > '5' and x.b <> 'v1'",
        [
            "Hash Join",
            "  Hash Cond: (x.a = s.a)",
            "  ->  Seq Scan on e x",
            "        Filter: ((b <> 'v1'::text) AND ((a)::text > '5'::text))",
            "  ->  Hash",
            "        ->  Seq Scan on s",
        ],
    ),
    "a scan filter's conjuncts in cost order": (
        "RP-406",
        _ANALYSED,
        "explain (costs off) select * from e where a + 1 > 996 and b = 'v1'",
        [
            "Seq Scan on e",
            "  Filter: ((b = 'v1'::text) AND ((a + 1) > 996))",
        ],
    ),
    # An inner join's ON conjunct over one table is that table's scan
    # Filter (`distribute_qual_to_rels`), not part of the Join Filter.
    "analyze of an inner join's one-table ON conjunct": (
        "RP-391",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s join e on s.a < e.a and s.a > 25",
        [
            "Nested Loop (actual rows=4860 loops=1)",
            "  Join Filter: (s.a < e.a)",
            "  Rows Removed by Join Filter: 140",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Materialize (actual rows=5 loops=1000)",
            "        ->  Seq Scan on s (actual rows=5 loops=1)",
            "              Filter: (a > 25)",
            "              Rows Removed by Filter: 25",
        ],
    ),
    # Fixed: every ON conjunct over one table is its table's scan Filter,
    # and the join was a plain cross product with no Join Filter.
    "analyze of an inner join whose ON conjuncts each read one table": (
        "RP-392",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s join e on s.a > 25 and e.a > 990",
        [
            "Nested Loop (actual rows=50 loops=1)",
            "  ->  Seq Scan on e (actual rows=10 loops=1)",
            "        Filter: (a > 990)",
            "        Rows Removed by Filter: 990",
            "  ->  Materialize (actual rows=5 loops=10)",
            "        ->  Seq Scan on s (actual rows=5 loops=1)",
            "              Filter: (a > 25)",
            "              Rows Removed by Filter: 25",
        ],
    ),
    # An inner join nested inside an outer join: its one-table ON conjunct
    # is its table's scan Filter (RP-393, fixed); the nested join was
    # priced as two tables are, the loop above it materialised it, and
    # ANALYZE counted it once under the Materialize (RP-978, fixed).
    "analyze of an inner join under an outer join with a one-table ON conjunct": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join (e join k on e.a > 998 and k.a = e.a) on true",
        [
            "Nested Loop Left Join (actual rows=60 loops=1)",
            "  ->  Seq Scan on s (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=2 loops=30)",
            "        ->  Nested Loop (actual rows=2 loops=1)",
            "              ->  Seq Scan on e (actual rows=2 loops=1)",
            "                    Filter: (a > 998)",
            "                    Rows Removed by Filter: 998",
            "              ->  Index Scan using k_pkey on k (actual rows=1 loops=2)",
            "                    Index Cond: (a = e.a)",
        ],
    ),
    # An inner join nested on a LEFT join's nullable side, priced: the
    # pair as the two tables it joins, the LEFT join over the pair's
    # cheapest path as over any relation (RP-978, fixed).
    "a nested loop left join materialises a priced inner join": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain select * from s left join (e join k on e.a > 998 and k.a = e.a) on true",
        [
            "Nested Loop Left Join  (cost=0.28..36.16 rows=60 width=34)",
            "  ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
            "  ->  Materialize  (cost=0.28..34.11 rows=2 width=14)",
            "        ->  Nested Loop  (cost=0.28..34.10 rows=2 width=14)",
            "              ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "                    Filter: (a > 998)",
            "              ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "                    Index Cond: (a = e.a)",
        ],
    ),
    "a hash right join probes with a nested inner join": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain select * from s left join (e join k on e.a < k.a) on s.a = e.a and k.b = 'v3'",
        [
            "Hash Right Join  (cost=1.68..1669.42 rows=1000 width=34)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Nested Loop  (cost=0.00..1532.75 rows=33333 width=14)",
            "        Join Filter: (e.a < k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..18.00 rows=100 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..17.50 rows=100 width=7)",
            "                    Filter: (b = 'v3'::text)",
            "  ->  Hash  (cost=1.30..1.30 rows=30 width=20)",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
        ],
    ),
    "a hash left join hashes a nested hash join": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain select * from s left join (e join s s2 on e.a = s2.a)"
        " on s.a = e.a and s2.c = 'xx'",
        [
            "Hash Left Join  (cost=20.16..21.58 rows=30 width=47)",
            "  Hash Cond: (s.a = e.a)",
            "  ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
            "  ->  Hash  (cost=20.15..20.15 rows=1 width=27)",
            "        ->  Hash Join  (cost=1.39..20.15 rows=1 width=27)",
            "              Hash Cond: (e.a = s2.a)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "              ->  Hash  (cost=1.38..1.38 rows=1 width=20)",
            "                    ->  Seq Scan on s s2  (cost=0.00..1.38 rows=1 width=20)",
            "                          Filter: (c = 'xx'::text)",
        ],
    ),
    # The nested join's rows carry the LEFT join's key up to it, but pass
    # above it only what the query reads (`build_joinrel_tlist`).
    "a nested join passes above the left join only what the query reads": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain select s.a from s left join (e join k on e.a = k.a) on s.a = e.a",
        [
            "Hash Right Join  (cost=29.18..50.86 rows=30 width=4)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=4)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=4)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=4)",
            "  ->  Hash  (cost=1.30..1.30 rows=30 width=4)",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=4)",
        ],
    ),
    # A LEFT join keyed on a column a B-tree of the pair's table leads
    # with was not priced: the pair could take a path parameterized by the
    # preserved table, which was not weighed (RP-978, fixed).
    "a nested join keyed on an indexed column under a left join": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain select * from s left join (e join k on k.a = e.a) on s.a = k.a",
        [
            "Hash Right Join  (cost=29.18..50.86 rows=30 width=34)",
            "  Hash Cond: (k.a = s.a)",
            "  ->  Hash Join  (cost=27.50..45.14 rows=1000 width=14)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "              ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=1.30..1.30 rows=30 width=20)",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
        ],
    ),
    # Over two rows PostgreSQL 15.20 loops into the pair, its key table
    # probed by the outer row: unpriced, and drawn as a hash join (RP-978,
    # fixed).
    "a left join loops into a pair probed by its key": (
        "RP-978:fixed",
        _ANALYSED_TWO,
        "explain select * from s2 left join (e join k on k.a = e.a) on s2.a = k.a",
        [
            "Nested Loop Left Join  (cost=8.30..44.62 rows=2 width=20)",
            "  ->  Seq Scan on s2  (cost=0.00..1.02 rows=2 width=6)",
            "  ->  Hash Join  (cost=8.30..25.94 rows=1 width=14)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "        ->  Hash  (cost=8.29..8.29 rows=1 width=7)",
            "              ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "                    Index Cond: (a = s2.a)",
        ],
    ),
    # Its target lists, the probe's column prefixed (RP-978, fixed).
    "verbose of a left join looping into a pair probed by its key": (
        "RP-978:fixed",
        _ANALYSED_TWO,
        "explain (verbose, costs off)"
        " select * from s2 left join (e join k on k.a = e.a) on s2.a = k.a",
        [
            "Nested Loop Left Join",
            "  Output: s2.a, s2.c, e.a, e.b, k.a, k.b",
            "  ->  Seq Scan on public.s2",
            "        Output: s2.a, s2.c",
            "  ->  Hash Join",
            "        Output: e.a, e.b, k.a, k.b",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a, k.b",
            "              ->  Index Scan using k_pkey on public.k",
            "                    Output: k.a, k.b",
            "                    Index Cond: (k.a = s2.a)",
        ],
    ),
    # That plan's rows come in the outer table's order; they came in the
    # hash right join's, 1 then 2 (RP-978, fixed).
    "rows of a left join looping into a pair keep the outer order": (
        "RP-978:fixed",
        _ANALYSED_TWO,
        "select * from s2 left join (e join k on k.a = e.a) on s2.a = k.a",
        [
            "2",
            "1",
        ],
    ),
    # A merge join's presorted input priced as an index-only scan was
    # drawn as an Index Scan (RP-1299, fixed).
    "a presorted merge join input is read index-only": (
        "RP-1299:fixed",
        _FEW_NULL_KEYS,
        "explain select e.b from e join k on k.a = e.a",
        [
            "Merge Join  (cost=1.54..2.08 rows=8 width=3)",
            "  Merge Cond: (k.a = e.a)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=4)",
            "  ->  Sort  (cost=1.27..1.29 rows=10 width=7)",
            "        Sort Key: e.a",
            "        ->  Seq Scan on e  (cost=0.00..1.10 rows=10 width=7)",
        ],
    ),
    # So was one under a LEFT join's hash (RP-1299, fixed).
    "a merge under a left join's hash reads an index-only side": (
        "RP-1299:fixed",
        [
            "create table i3000 (a int primary key, b int, c text)",
            "create index i3000_b on i3000 (b)",
            "insert into i3000 select g, g % 50, 'c' || (g % 17) from generate_series(1, 3000) g",
            "create table s30 (a int, b int, c text)",
            "insert into s30 select g, g % 7 + g, 'x' from generate_series(1, 30) g",
            "create table n300 (a int, b int, c text)",
            "insert into n300 select g, g % 40, 'y' from generate_series(1, 300) g",
            "analyze i3000",
            "analyze s30",
            "analyze n300",
        ],
        "explain select z.a, y.c from i3000 x join s30 y on x.a = y.b"
        " right join n300 z on z.b = y.a",
        [
            "Hash Left Join  (cost=4.42..12.80 rows=300 width=6)",
            "  Hash Cond: (z.b = y.a)",
            "  ->  Seq Scan on n300 z  (cost=0.00..5.00 rows=300 width=8)",
            "  ->  Hash  (cost=4.05..4.05 rows=30 width=6)",
            "        ->  Merge Join  (cost=2.32..4.05 rows=30 width=6)",
            "              Merge Cond: (x.a = y.b)",
            "              ->  Index Only Scan using i3000_pkey on i3000 x"
            "  (cost=0.28..109.28 rows=3000 width=4)",
            "              ->  Sort  (cost=2.04..2.11 rows=30 width=10)",
            "                    Sort Key: y.b",
            "                    ->  Seq Scan on s30 y  (cost=0.00..1.30 rows=30 width=10)",
        ],
    ),
    # Its matched tuples ignored the keys' NULL fraction, so it cost too
    # much (RP-1483, fixed).
    "a presorted merge join counts its keys' nulls": (
        "RP-1483:fixed",
        _FEW_NULL_KEYS,
        "explain select * from e join k on k.a = e.a",
        [
            "Merge Join  (cost=1.54..2.08 rows=8 width=14)",
            "  Merge Cond: (k.a = e.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            "  ->  Sort  (cost=1.27..1.29 rows=10 width=7)",
            "        Sort Key: e.a",
            "        ->  Seq Scan on e  (cost=0.00..1.10 rows=10 width=7)",
        ],
    ),
    # Still open: its startup is 1.54 here (RP-1480).
    "a merge join sorting an indexed side starts after the rows it skips": (
        "RP-1480",
        _FEW_INDEXED_KEYS,
        "explain select * from e join k on k.a = e.a",
        [
            "Merge Join  (cost=1.59..2.19 rows=10 width=14)",
            "  Merge Cond: (k.a = e.a)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            "  ->  Sort  (cost=1.27..1.29 rows=10 width=7)",
            "        Sort Key: e.a",
            "        ->  Seq Scan on e  (cost=0.00..1.10 rows=10 width=7)",
        ],
    ),
    # Still open: the pair read in its key's order is weighed, not drawn
    # (RP-978).
    "a merge right join over a nested loop in its key's order": (
        "RP-978",
        _ANALYSED_THIRTY,
        "explain select s.c, e.b from s left join (k join e on k.b = e.b) on s.a = k.a",
        [
            "Merge Right Join  (cost=2.31..506.63 rows=3000 width=19)",
            "  Merge Cond: (k.a = s.a)",
            "  ->  Nested Loop  (cost=0.28..15060.77 rows=100000 width=7)",
            "        Join Filter: (k.b = e.b)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..43.27 rows=1000 width=7)",
            "        ->  Materialize  (cost=0.00..20.00 rows=1000 width=3)",
            "              ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)",
            "  ->  Sort  (cost=2.04..2.11 rows=30 width=20)",
            "        Sort Key: s.a",
            "        ->  Seq Scan on s  (cost=0.00..1.30 rows=30 width=20)",
        ],
    ),
    # Still open: no counts below the loop (RP-978).
    "analyze of a nested loop into a parameterized hash join": (
        "RP-978",
        _ANALYSED_TWO,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s2 left join (e join k on k.a = e.a) on s2.a = k.a",
        [
            "Nested Loop Left Join (actual rows=2 loops=1)",
            "  ->  Seq Scan on s2 (actual rows=2 loops=1)",
            "  ->  Hash Join (actual rows=1 loops=2)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e (actual rows=1000 loops=2)",
            "        ->  Hash (actual rows=1 loops=2)",
            "              Buckets: 1024  Batches: 1  Memory Usage: 9kB",
            "              ->  Index Scan using k_pkey on k (actual rows=1 loops=2)",
            "                    Index Cond: (a = s2.a)",
        ],
    ),
    # Still open: 1 then 2 here (RP-1481).
    "rows of a left join into a pair of index scans keep the outer order": (
        "RP-1481",
        _indexed_pair("g % 50 + 1"),
        "select * from s left join (e join k on k.a = e.a and e.b = 'v3') on s.a = k.a",
        [
            "2",
            "1",
        ],
    ),
    # Still open: 1, 2, 1 here (RP-1481). Each row of 1 matches 334 rows.
    "rows of a merge right join over a nested loop come in key order": (
        "RP-1481",
        _indexed_pair("case when g % 3 = 0 then 1 else g end"),
        "select * from s left join (e join k on k.c = e.a) on s.a = k.a",
        ["1"] * 334 + ["2"],
    ),
    # ANALYZE's counts below a Hash Right Join probing with the pair's
    # nested loop, which printed no actual block below its top (RP-978,
    # fixed).
    "analyze of a hash right join over a nested loop": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join (e join k on e.a < k.a) on s.a = e.a and k.b = 'v3'",
        [
            "Hash Right Join (actual rows=2946 loops=1)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Nested Loop (actual rows=49700 loops=1)",
            "        Join Filter: (e.a < k.a)",
            "        Rows Removed by Join Filter: 50300",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
            "        ->  Materialize (actual rows=100 loops=1000)",
            "              ->  Seq Scan on k (actual rows=100 loops=1)",
            "                    Filter: (b = 'v3'::text)",
            "                    Rows Removed by Filter: 900",
            "  ->  Hash (actual rows=30 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 10kB",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    # ANALYZE of a Hash Right Join probing with a lower hash join over the
    # pair, which printed no actual block below its top (RP-978, fixed):
    # the lower Hash's tuples hold what the query reads of the pair, all
    # of `k` here and only its key below.
    "analyze of a hash right join over a hash join": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from s left join (e join k on e.a = k.a) on s.a = e.a",
        [
            "Hash Right Join (actual rows=30 loops=1)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Hash Join (actual rows=1000 loops=1)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
            "        ->  Hash (actual rows=1000 loops=1)",
            "              Buckets: 1024  Batches: 1  Memory Usage: 47kB",
            "              ->  Seq Scan on k (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=30 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 10kB",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    "analyze of a hash right join over a hash join reading only its key": (
        "RP-978:fixed",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select s.a from s left join (e join k on e.a = k.a) on s.a = e.a",
        [
            "Hash Right Join (actual rows=30 loops=1)",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Hash Join (actual rows=1000 loops=1)",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
            "        ->  Hash (actual rows=1000 loops=1)",
            "              Buckets: 1024  Batches: 1  Memory Usage: 44kB",
            "              ->  Seq Scan on k (actual rows=1000 loops=1)",
            "  ->  Hash (actual rows=30 loops=1)",
            "        Buckets: 1024  Batches: 1  Memory Usage: 10kB",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    # RP-1121, fixed: VERBOSE of a join nested in an outer join printed no
    # `Output` and no qualified quals; every node prints its target list,
    # the nested join's and the Materialize's its join relation's.
    "verbose of an inner join nested in a left join": (
        "RP-1121",
        _ANALYSED_THIRTY,
        "explain (verbose, costs off)"
        " select * from s left join (e join k on e.a > 998 and k.a = e.a) on true",
        [
            "Nested Loop Left Join",
            "  Output: s.a, s.c, e.a, e.b, k.a, k.b",
            "  ->  Seq Scan on public.s",
            "        Output: s.a, s.c",
            "  ->  Materialize",
            "        Output: e.a, e.b, k.a, k.b",
            "        ->  Nested Loop",
            "              Output: e.a, e.b, k.a, k.b",
            "              Inner Unique: true",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b",
            "                    Filter: (e.a > 998)",
            "              ->  Index Scan using k_pkey on public.k",
            "                    Output: k.a, k.b",
            "                    Index Cond: (k.a = e.a)",
        ],
    ),
    # RP-1121, fixed: the nested join, and the Materialize over it, return
    # only the columns needed above it; its scans their physical lists.
    "verbose of a nested join returning only the columns above it": (
        "RP-1121",
        _ANALYSED_THIRTY,
        "explain (verbose, costs off)"
        " select s.c, k.b from s left join (e join k on e.a > 998 and k.a = e.a) on true",
        [
            "Nested Loop Left Join",
            "  Output: s.c, k.b",
            "  ->  Seq Scan on public.s",
            "        Output: s.a, s.c",
            "  ->  Materialize",
            "        Output: k.b",
            "        ->  Nested Loop",
            "              Output: k.b",
            "              Inner Unique: true",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b",
            "                    Filter: (e.a > 998)",
            "              ->  Index Scan using k_pkey on public.k",
            "                    Output: k.a, k.b",
            "                    Index Cond: (k.a = e.a)",
        ],
    ),
    # RP-1121, fixed: a Hash Right Join probing with the nested hash join,
    # the outer ON's column kept in the nested join's list, the hashed
    # relation its `reltarget`.
    "verbose of a hash right join over a nested hash join": (
        "RP-1121",
        _ANALYSED_THIRTY,
        "explain (verbose, costs off)"
        " select s.c from s left join (e join k on k.a = e.a) on s.a = e.a",
        [
            "Hash Right Join",
            "  Output: s.c",
            "  Hash Cond: (e.a = s.a)",
            "  ->  Hash Join",
            "        Output: e.a",
            "        Inner Unique: true",
            "        Hash Cond: (e.a = k.a)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b",
            "        ->  Hash",
            "              Output: k.a",
            "              ->  Seq Scan on public.k",
            "                    Output: k.a",
            "  ->  Hash",
            "        Output: s.c, s.a",
            "        ->  Seq Scan on public.s",
            "              Output: s.c, s.a",
        ],
    ),
    # RP-966, in part, fixed: an inner ON's conjunct over one relation is
    # that relation's restriction, its scan's `Filter`, as a WHERE's is;
    # an Index Only Scan returns its index's target list.
    "verbose of an inner join whose on restricts one relation": (
        "RP-966:fixed",
        _ANALYSED,
        "explain (verbose, costs off) select e.b from e join k on e.a > 998 and k.a = e.a",
        [
            "Nested Loop",
            "  Output: e.b",
            "  Inner Unique: true",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b",
            "        Filter: (e.a > 998)",
            "  ->  Index Only Scan using k_pkey on public.k",
            "        Output: k.a",
            "        Index Cond: (k.a = e.a)",
        ],
    ),
    # Part of RP-978, fixed: an inner join whose range on the outer key
    # leaves a few rows is the nested loop into the inner's unique key
    # index, parameterized by the outer row, priced.
    "a range on the join key of a unique inner is a parameterized nested loop": (
        "RP-978:fixed",
        _ANALYSED,
        "explain select * from e join k on k.a = e.a where e.a > 998",
        [
            "Nested Loop  (cost=0.28..34.10 rows=2 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a > 998)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "verbose of a parameterized nested loop into a unique key": (
        "RP-978:fixed",
        _ANALYSED,
        "explain verbose select * from e join k on k.a = e.a where e.a > 998",
        [
            "Nested Loop  (cost=0.28..34.10 rows=2 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Inner Unique: true",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=2 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a > 998)",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.29 rows=1 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: (k.a = e.a)",
        ],
    ),
    "analyze of a parameterized nested loop into a unique key": (
        "RP-978:fixed",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from e join k on k.a = e.a where e.a > 998",
        [
            "Nested Loop (actual rows=2 loops=1)",
            "  ->  Seq Scan on e (actual rows=2 loops=1)",
            "        Filter: (a > 998)",
            "        Rows Removed by Filter: 998",
            "  ->  Index Scan using k_pkey on k (actual rows=1 loops=2)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    "a parameterized nested loop's inner keeps its own filter": (
        "RP-978:fixed",
        _ANALYSED,
        "explain select * from e join k on k.a = e.a where e.a > 998 and k.b = 'v9'",
        [
            "Nested Loop  (cost=0.28..34.25 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a > 998)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = e.a)",
            "        Filter: (b = 'v9'::text)",
        ],
    ),
    # The parameterized inner read index-only (RP-978, fixed).
    "a parameterized nested loop's inner read index-only": (
        "RP-978:fixed",
        _ANALYSED,
        "explain select e.b from e join k on k.a = e.a where e.a > 998",
        [
            "Nested Loop  (cost=0.28..34.10 rows=2 width=3)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a > 998)",
            "  ->  Index Only Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (a = e.a)",
        ],
    ),
    # Bounds on both sides' keys: the inner's bound joins its parameterized
    # Index Cond (RP-978, fixed).
    "a bound on the inner key joins the parameterized index cond": (
        "RP-978:fixed",
        _ANALYSED,
        "explain select * from e join k on k.a = e.a where e.a > 998 and k.a < 2000",
        [
            "Nested Loop  (cost=0.28..34.11 rows=2 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
            "        Filter: (a > 998)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: ((a = e.a) AND (a < 2000))",
        ],
    ),
    "verbose of a bound on the inner key in the parameterized index cond": (
        "RP-978:fixed",
        _ANALYSED,
        "explain verbose select * from e join k on k.a = e.a where e.a > 998 and k.a < 2000",
        [
            "Nested Loop  (cost=0.28..34.11 rows=2 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Inner Unique: true",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=2 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a > 998)",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.29 rows=1 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: ((k.a = e.a) AND (k.a < 2000))",
        ],
    ),
    "a bounded parameterized inner keeps its own filter": (
        "RP-978:fixed",
        _ANALYSED,
        "explain verbose select * from e join k on k.a = e.a"
        " where e.a > 998 and k.a < 2000 and k.b = 'v9'",
        [
            "Nested Loop  (cost=0.28..34.25 rows=1 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Inner Unique: true",
            "  ->  Seq Scan on public.e  (cost=0.00..17.50 rows=2 width=7)",
            "        Output: e.a, e.b",
            "        Filter: (e.a > 998)",
            "  ->  Index Scan using k_pkey on public.k  (cost=0.28..8.30 rows=1 width=7)",
            "        Output: k.a, k.b",
            "        Index Cond: ((k.a = e.a) AND (k.a < 2000))",
            "        Filter: (k.b = 'v9'::text)",
        ],
    ),
    "verbose of a hashed side read through its key's index": (
        "RP-978:fixed",
        _ANALYSED,
        "explain verbose select * from e join k on k.a = e.a where k.a < 10",
        [
            "Hash Join  (cost=8.54..26.18 rows=9 width=14)",
            "  Output: e.a, e.b, k.a, k.b",
            "  Inner Unique: true",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on public.e  (cost=0.00..15.00 rows=1000 width=7)",
            "        Output: e.a, e.b",
            "  ->  Hash  (cost=8.43..8.43 rows=9 width=7)",
            "        Output: k.a, k.b",
            "        ->  Index Scan using k_pkey on public.k  (cost=0.28..8.43 rows=9 width=7)",
            "              Output: k.a, k.b",
            "              Index Cond: (k.a < 10)",
        ],
    ),
    # The hashed side read through its key's index is a path the unique
    # key's merge and nested loops weigh too (RP-978, fixed).
    "a range on the hashed side's key reads it through its index": (
        "RP-978:fixed",
        _ANALYSED,
        "explain select * from e join k on k.a = e.a where k.a < 10",
        [
            "Hash Join  (cost=8.54..26.18 rows=9 width=14)",
            "  Hash Cond: (e.a = k.a)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=8.43..8.43 rows=9 width=7)",
            "        ->  Index Scan using k_pkey on k  (cost=0.28..8.43 rows=9 width=7)",
            "              Index Cond: (a < 10)",
        ],
    ),
    # A constant the class generates for the inner side's indexed column
    # is that index scan's Index Cond, not a Filter (RP-977, fixed).
    "an equivalence class's generated constant is the inner index's cond": (
        "RP-977:fixed",
        _ANALYSED,
        "explain select * from e, k where e.a = k.a and e.a = 5",
        [
            "Nested Loop  (cost=0.28..25.80 rows=1 width=14)",
            "  ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "        Filter: (a = 5)",
            "  ->  Index Scan using k_pkey on k  (cost=0.28..8.29 rows=1 width=7)",
            "        Index Cond: (a = 5)",
        ],
    ),
    # A join's equivalence classes drop a repeated conjunct (RP-402, fixed)
    # (`process_equivalence` finds it redundant): the equality between the
    # tables is one hash clause, priced once (found while working RP-388).
    "comma join with a repeated join equality": (
        "RP-402",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and e.b = k.b",
        [
            "Hash Join  (cost=27.50..1170.00 rows=100000 width=14)",
            "  Hash Cond: (e.b = k.b)",
            "  ->  Seq Scan on e  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    # ... and a repeated `column = constant` is one scan Filter.
    "comma join with a repeated constant equality": (
        "RP-402",
        _ANALYSED,
        "explain select * from e, k where e.b = k.b and e.a = 5 and e.a = 5",
        [
            "Hash Join  (cost=17.51..37.26 rows=100 width=14)",
            "  Hash Cond: (k.b = e.b)",
            "  ->  Seq Scan on k  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=17.50..17.50 rows=1 width=7)",
            "        ->  Seq Scan on e  (cost=0.00..17.50 rows=1 width=7)",
            "              Filter: (a = 5)",
        ],
    ),
    # A constant true conjunct of an ON was printed as a Join Filter; it is
    # folded away, as `eval_const_expressions` does (found while working
    # RP-392, fixed).
    "analyze of an inner join whose ON has a constant true conjunct": (
        "RP-394",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select s.a, e.a from s join e on true and s.a > 29",
        [
            "Nested Loop (actual rows=1000 loops=1)",
            "  ->  Seq Scan on s (actual rows=1 loops=1)",
            "        Filter: (a > 29)",
            "        Rows Removed by Filter: 29",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    # A LEFT Nested Loop with no Join Filter printed no counts below it
    # (found while working RP-394, fixed).
    "analyze of a left join on true": (
        "RP-396",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select s.a, e.a from s left join e on true",
        [
            "Nested Loop Left Join (actual rows=30000 loops=1)",
            "  ->  Seq Scan on s (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=1000 loops=30)",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    "analyze of a left join whose ON has a constant true conjunct": (
        "RP-394",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select s.a, e.a from s left join e on true and s.a < e.a",
        [
            "Nested Loop Left Join (actual rows=29535 loops=1)",
            "  Join Filter: (s.a < e.a)",
            "  Rows Removed by Join Filter: 465",
            "  ->  Seq Scan on s (actual rows=30 loops=1)",
            "  ->  Materialize (actual rows=1000 loops=30)",
            "        ->  Seq Scan on e (actual rows=1000 loops=1)",
        ],
    ),
    "analyze of an inner join on true": (
        "RP-394",
        _ANALYSED_THIRTY,
        "explain (analyze, costs off, timing off, summary off)"
        " select s.a, e.a from s join e on true",
        [
            "Nested Loop (actual rows=30000 loops=1)",
            "  ->  Seq Scan on e (actual rows=1000 loops=1)",
            "  ->  Materialize (actual rows=30 loops=1000)",
            "        ->  Seq Scan on s (actual rows=30 loops=1)",
        ],
    ),
    # ------------- RP-383 EXPLAIN ANALYZE counters of a user table's scans
    "analyze of a user table's index-only scan": (
        "RP-383",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off) select a from k where a = 5",
        [
            "Index Only Scan using k_pkey on k (actual rows=1 loops=1)",
            "  Index Cond: (a = 5)",
            "  Heap Fetches: 1",
        ],
    ),
    "analyze of a user table's bitmap scan": (
        "RP-383",
        _N,
        "explain (analyze, costs off, timing off, summary off) select * from n where b = 7",
        [
            "Bitmap Heap Scan on n (actual rows=100 loops=1)",
            "  Recheck Cond: (b = 7)",
            "  Heap Blocks: exact=27",
            "  ->  Bitmap Index Scan on n_b (actual rows=100 loops=1)",
            "        Index Cond: (b = 7)",
        ],
    ),
    # ----------------------- RP-384 what ANALYZE's scan counters still miss
    # Split from RP-384 and fixed: an index scan's Filter counts the rows
    # its Index Cond fetched and it rejected (`nfiltered1`).
    "analyze of an index scan's filter": (
        "RP-383",
        _ANALYSED,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from k where a < 30 and b = 'v5'",
        [
            "Index Scan using k_pkey on k (actual rows=3 loops=1)",
            "  Index Cond: (a < 30)",
            "  Filter: (b = 'v5'::text)",
            "  Rows Removed by Filter: 26",
        ],
    ),
    # Fixed: a dead version's index entry is read as PostgreSQL's scan
    # reads it, until VACUUM removes it or a scan marks it dead to all.
    "analyze of an index-only scan over a dead version": (
        "RP-384:fixed",
        _ANALYSED + ["update k set b = 'z' where a = 5"],
        "explain (analyze, costs off, timing off, summary off) select a from k where a = 5",
        [
            "Index Only Scan using k_pkey on k (actual rows=1 loops=1)",
            "  Index Cond: (a = 5)",
            "  Heap Fetches: 2",
        ],
    ),
    # Fixed: a bitmap whose pages outgrew `work_mem` went lossy
    # (`tbm_lossify`, over `tidbitmap.c`'s page table): PostgreSQL 15.20
    # rechecks every tuple of a lossy page.
    "analyze of a bitmap past work_mem": (
        "RP-384:fixed",
        _BIG,
        "explain (analyze, costs off, timing off, summary off) select * from big where b = 7",
        [
            "Bitmap Heap Scan on big (actual rows=6000 loops=1)",
            "  Recheck Cond: (b = 7)",
            "  Rows Removed by Index Recheck: 114504",
            "  Heap Blocks: exact=811 lossy=517",
            "  ->  Bitmap Index Scan on big_b (actual rows=6000 loops=1)",
            "        Index Cond: (b = 7)",
        ],
    ),
    # A BitmapOr's arms add to one bitmap (`MultiExecBitmapOr`), which goes
    # lossy the same way; a range qual's TIDs arrive in key order.
    "analyze of a BitmapOr past work_mem": (
        "RP-384:fixed",
        _BIG,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from big where b = 7 or b = 9",
        [
            "Bitmap Heap Scan on big (actual rows=12000 loops=1)",
            "  Recheck Cond: ((b = 7) OR (b = 9))",
            "  Rows Removed by Index Recheck: 112173",
            "  Heap Blocks: exact=811 lossy=517",
            "  ->  BitmapOr (actual rows=0 loops=1)",
            "        ->  Bitmap Index Scan on big_b (actual rows=6000 loops=1)",
            "              Index Cond: (b = 7)",
            "        ->  Bitmap Index Scan on big_b (actual rows=6000 loops=1)",
            "              Index Cond: (b = 9)",
        ],
    ),
    "analyze of a range bitmap past work_mem": (
        "RP-384:fixed",
        _BIG,
        "explain (analyze, costs off, timing off, summary off) select * from big where b < 2",
        [
            "Bitmap Heap Scan on big (actual rows=12000 loops=1)",
            "  Recheck Cond: (b < 2)",
            "  Rows Removed by Index Recheck: 112152",
            "  Heap Blocks: exact=811 lossy=517",
            "  ->  Bitmap Index Scan on big_b (actual rows=12000 loops=1)",
            "        Index Cond: (b < 2)",
        ],
    ),
    "analyze of a bitmap past work_mem, json": (
        "RP-384:fixed",
        _BIG,
        "explain (analyze, costs off, timing off, summary off, format json)"
        " select * from big where b = 7",
        [
            '[\n  {\n    "Plan": {\n      "Node Type": "Bitmap Heap Scan",\n'
            '      "Parallel Aware": false,\n      "Async Capable": false,\n'
            '      "Relation Name": "big",\n      "Alias": "big",\n'
            '      "Actual Rows": 6000,\n      "Actual Loops": 1,\n'
            '      "Recheck Cond": "(b = 7)",\n'
            '      "Rows Removed by Index Recheck": 114504,\n'
            '      "Exact Heap Blocks": 811,\n      "Lossy Heap Blocks": 517,\n'
            '      "Plans": [\n        {\n'
            '          "Node Type": "Bitmap Index Scan",\n'
            '          "Parent Relationship": "Outer",\n'
            '          "Parallel Aware": false,\n'
            '          "Async Capable": false,\n          "Index Name": "big_b",\n'
            '          "Actual Rows": 6000,\n          "Actual Loops": 1,\n'
            '          "Index Cond": "(b = 7)"\n        }\n      ]\n    },\n'
            '    "Triggers": [\n    ]\n  }\n]',
        ],
    ),
    # A bitmap that reads no page prints no `Heap Blocks` line
    # (`show_tidbitmap_info`); it once printed `exact=0`.
    "analyze of an empty bitmap": (
        "RP-384:fixed",
        _N10 + ["set local enable_indexscan = off"],
        "explain (analyze, costs off, timing off, summary off) select * from n where b = 77",
        [
            "Bitmap Heap Scan on n (actual rows=0 loops=1)",
            "  Recheck Cond: (b = 77)",
            "  ->  Bitmap Index Scan on n_b (actual rows=0 loops=1)",
            "        Index Cond: (b = 77)",
        ],
    ),
    # Found while working RP-384 and fixed: a Bitmap Heap Scan's Filter
    # counts the rows it removed from those its Recheck Cond kept, a
    # BitmapOr's under a WHERE of another conjunct too, and a lossy one's
    # beside its recheck count.
    "analyze of a bitmap heap scan's filter": (
        "RP-1298:fixed",
        _N10 + ["set local enable_indexscan = off"],
        "explain (analyze, costs off, timing off, summary off)"
        " select * from n where b = 7 and a > 500",
        [
            "Bitmap Heap Scan on n (actual rows=50 loops=1)",
            "  Recheck Cond: (b = 7)",
            "  Filter: (a > 500)",
            "  Rows Removed by Filter: 50",
            "  Heap Blocks: exact=6",
            "  ->  Bitmap Index Scan on n_b (actual rows=100 loops=1)",
            "        Index Cond: (b = 7)",
        ],
    ),
    "analyze of a BitmapOr's filter": (
        "RP-1298:fixed",
        _N10 + ["set local enable_indexscan = off"],
        "explain (analyze, costs off, timing off, summary off)"
        " select * from n where (b = 7 or b = 8) and a > 500",
        [
            "Bitmap Heap Scan on n (actual rows=100 loops=1)",
            "  Recheck Cond: ((b = 7) OR (b = 8))",
            "  Filter: (a > 500)",
            "  Rows Removed by Filter: 100",
            "  Heap Blocks: exact=6",
            "  ->  BitmapOr (actual rows=0 loops=1)",
            "        ->  Bitmap Index Scan on n_b (actual rows=100 loops=1)",
            "              Index Cond: (b = 7)",
            "        ->  Bitmap Index Scan on n_b (actual rows=100 loops=1)",
            "              Index Cond: (b = 8)",
        ],
    ),
    "analyze of a lossy bitmap's filter": (
        "RP-1298:fixed",
        _BIG,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from big where b = 7 and a > 100000",
        [
            "Bitmap Heap Scan on big (actual rows=4000 loops=1)",
            "  Recheck Cond: (b = 7)",
            "  Rows Removed by Index Recheck: 114504",
            "  Filter: (a > 100000)",
            "  Rows Removed by Filter: 2000",
            "  Heap Blocks: exact=811 lossy=517",
            "  ->  Bitmap Index Scan on big_b (actual rows=6000 loops=1)",
            "        Index Cond: (b = 7)",
        ],
    ),
    # Found while working RP-384 and fixed: an Index Scan without a Filter
    # still has its recheck count, which a structured format prints as 0.
    "analyze of an index scan without a filter, json": (
        "RP-1298:fixed",
        _N10,
        "explain (analyze, costs off, timing off, summary off, format json)"
        " select * from n where b = 77",
        [
            '[\n  {\n    "Plan": {\n      "Node Type": "Index Scan",\n'
            '      "Parallel Aware": false,\n      "Async Capable": false,\n'
            '      "Scan Direction": "Forward",\n      "Index Name": "n_b",\n'
            '      "Relation Name": "n",\n      "Alias": "n",\n'
            '      "Actual Rows": 0,\n      "Actual Loops": 1,\n'
            '      "Index Cond": "(b = 77)",\n'
            '      "Rows Removed by Index Recheck": 0\n    },\n'
            '    "Triggers": [\n    ]\n  }\n]',
        ],
    ),
    # Split from RP-384 and fixed: a BitmapOr prints `actual rows=0`, each
    # arm's Bitmap Index Scan its own tuples, and the heap scan the pages
    # of their union.
    "analyze of a BitmapOr": (
        "RP-383",
        _N,
        "explain (analyze, costs off, timing off, summary off)"
        " select * from n where b = 7 or b = 9",
        [
            "Bitmap Heap Scan on n (actual rows=200 loops=1)",
            "  Recheck Cond: ((b = 7) OR (b = 9))",
            "  Heap Blocks: exact=27",
            "  ->  BitmapOr (actual rows=0 loops=1)",
            "        ->  Bitmap Index Scan on n_b (actual rows=100 loops=1)",
            "              Index Cond: (b = 7)",
            "        ->  Bitmap Index Scan on n_b (actual rows=100 loops=1)",
            "              Index Cond: (b = 9)",
        ],
    ),
    # --------------------------------- RP-334 / RP-335 a catalog's index
    "a catalog read by its index": (
        "RP-334",
        [],
        "explain select oid from pg_class where relname = 'pg_class'",
        [
            "Index Scan using pg_class_relname_nsp_index on pg_class"
            "  (cost=0.27..8.29 rows=1 width=4)",
            "  Index Cond: (relname = 'pg_class'::name)",
        ],
    ),
    "a name compared with a literal": (
        "RP-335",
        ["set local enable_indexscan = off", "set local enable_bitmapscan = off"],
        "explain (costs off) select oid from pg_class where relname = 'pg_class'",
        ["Seq Scan on pg_class", "  Filter: (relname = 'pg_class'::name)"],
    ),
    "a catalog read by its oid index": (
        "RP-334",
        [],
        "explain select relname from pg_class where oid = 1259",
        [
            "Index Scan using pg_class_oid_index on pg_class  (cost=0.27..8.29 rows=1 width=64)",
            "  Index Cond: (oid = '1259'::oid)",
        ],
    ),
    "a type read by its oid index": (
        "RP-334",
        [],
        "explain select typname from pg_type where oid = 23",
        [
            "Index Scan using pg_type_oid_index on pg_type  (cost=0.28..8.29 rows=1 width=64)",
            "  Index Cond: (oid = '23'::oid)",
        ],
    ),
    "a function read by its name index": (
        "RP-334",
        [],
        "explain select oid from pg_proc where proname = 'now'",
        [
            "Index Scan using pg_proc_proname_args_nsp_index on pg_proc"
            "  (cost=0.28..8.30 rows=1 width=4)",
            "  Index Cond: (proname = 'now'::name)",
        ],
    ),
    "a catalog index scan with a filter": (
        "RP-334",
        [],
        "explain select oid, relkind from pg_class where relname = 'pg_type' and relkind = 'r'",
        [
            "Index Scan using pg_class_relname_nsp_index on pg_class"
            "  (cost=0.27..8.29 rows=1 width=5)",
            "  Index Cond: (relname = 'pg_type'::name)",
            "  Filter: (relkind = 'r'::\"char\")",
        ],
    ),
    "a small catalog is read sequentially": (
        "RP-334",
        [],
        "explain select oid from pg_namespace where nspname = 'public'",
        [
            "Seq Scan on pg_namespace  (cost=0.00..1.05 rows=1 width=4)",
            "  Filter: (nspname = 'public'::name)",
        ],
    ),
    "a catalog index scan without costs": (
        "RP-334",
        [],
        "explain (costs off) select oid from pg_class where relname = 'pg_class'",
        [
            "Index Scan using pg_class_relname_nsp_index on pg_class",
            "  Index Cond: (relname = 'pg_class'::name)",
        ],
    ),
    "a catalog seq scan turned off": (
        "RP-334",
        ["set local enable_seqscan = off"],
        "explain select oid from pg_class where relkind = 'r'",
        [
            "Seq Scan on pg_class  (cost=10000000000.00..10000000019.12 rows=68 width=4)",
            "  Filter: (relkind = 'r'::\"char\")",
        ],
    ),
    "a catalog index scan as json": (
        "RP-334",
        [],
        "explain (format json) select oid from pg_class where relname = 'pg_class'",
        [
            '[\n  {\n    "Plan": {\n      "Node Type": "Index Scan",\n'
            '      "Parallel Aware": false,\n      "Async Capable": false,\n'
            '      "Scan Direction": "Forward",\n'
            '      "Index Name": "pg_class_relname_nsp_index",\n'
            '      "Relation Name": "pg_class",\n      "Alias": "pg_class",\n'
            '      "Startup Cost": 0.27,\n      "Total Cost": 8.29,\n'
            '      "Plan Rows": 1,\n      "Plan Width": 4,\n'
            '      "Index Cond": "(relname = \'pg_class\'::name)"\n'
            "    }\n  }\n]"
        ],
    ),
    # ------------------------------------------------ found while working
    "a result of a function call": (
        "RP-340",
        [],
        "explain select current_setting('work_mem')",
        ["Result  (cost=0.00..0.01 rows=1 width=32)"],
    ),
    # Four calls cost 0.01 + 4 x 0.0025 = 0.02: the rounding shows each
    # call's cpu_operator_cost (PostgreSQL 15.19, fresh cluster).
    "a result of four session_user": (
        "RP-340",
        [],
        "explain select session_user, session_user, session_user, session_user",
        ["Result  (cost=0.00..0.02 rows=1 width=256)"],
    ),
    "a result of four void calls": (
        "RP-340",
        [],
        "explain select pg_sleep(0), pg_sleep(0), pg_sleep(0), pg_sleep(0)",
        ["Result  (cost=0.00..0.02 rows=1 width=16)"],
    ),
    "a result of nested calls": (
        "RP-340",
        [],
        "explain select pg_terminate_backend(pg_backend_pid()),"
        " pg_terminate_backend(pg_backend_pid())",
        ["Result  (cost=0.00..0.02 rows=1 width=2)"],
    ),
    "a result of four nextval": (
        "RP-340",
        ["create sequence rp340s"],
        "explain select nextval('rp340s'), nextval('rp340s'), nextval('rp340s'), nextval('rp340s')",
        ["Result  (cost=0.00..0.02 rows=1 width=32)"],
    ),
    "a result's one-time filter": (
        "RP-341",
        [],
        "explain select 1 where false",
        ["Result  (cost=0.00..0.01 rows=1 width=4)", "  One-Time Filter: false"],
    ),
    "a result's one-time filter folded to null": (
        "RP-341",
        [],
        "explain select 1 where 1 = null",
        ["Result  (cost=0.00..0.01 rows=1 width=4)", "  One-Time Filter: NULL::boolean"],
    ),
    "a result's one-time filter folded from operators": (
        "RP-341",
        [],
        "explain select 1, 'a' where 1 = 2 or false",
        ["Result  (cost=0.00..0.01 rows=1 width=36)", "  One-Time Filter: false"],
    ),
    "a result's one-time filter of a call": (
        "RP-342",
        [],
        "explain select 1 where current_setting('work_mem') <> ''",
        [
            "Result  (cost=0.01..0.01 rows=1 width=4)",
            "  One-Time Filter: (current_setting('work_mem'::text) <> ''::text)",
        ],
    ),
    "a result's true where drops its filter": (
        "RP-341",
        [],
        "explain select 1 where 1 = 1",
        ["Result  (cost=0.00..0.01 rows=1 width=4)"],
    ),
    "a catalog read index-only": (
        "RP-337",
        [],
        "explain select attname from pg_attribute where attrelid = 1259",
        [
            "Index Only Scan using pg_attribute_relid_attnam_index on pg_attribute"
            "  (cost=0.28..4.96 rows=39 width=64)",
            "  Index Cond: (attrelid = '1259'::oid)",
        ],
    ),
    "an index-only scan's heap fetches": (
        "RP-360",
        [],
        "explain (analyze, timing off, summary off)"
        " select attname from pg_attribute where attrelid = 1259",
        [
            "Index Only Scan using pg_attribute_relid_attnam_index on pg_attribute"
            "  (cost=0.28..4.96 rows=39 width=64) (actual rows=39 loops=1)",
            "  Index Cond: (attrelid = '1259'::oid)",
            "  Heap Fetches: 0",
        ],
    ),
    "a catalog read by a bitmap": (
        "RP-338",
        ["set local enable_indexscan = off"],
        "explain select oid from pg_class where relname = 'pg_class'",
        [
            "Bitmap Heap Scan on pg_class  (cost=4.28..8.29 rows=1 width=4)",
            "  Recheck Cond: (relname = 'pg_class'::name)",
            "  ->  Bitmap Index Scan on pg_class_relname_nsp_index"
            "  (cost=0.00..4.28 rows=1 width=0)",
            "        Index Cond: (relname = 'pg_class'::name)",
        ],
    ),
}


def run(dsn: str, setup: list[str], query: str) -> list[str]:
    with psycopg.connect(dsn) as c:
        # A JSON plan as its text, keys in the order printed.
        c.adapters.register_loader("json", TextLoader)
        try:
            for s in setup:
                c.execute(s)
            return [str(r[0]) for r in c.execute(query)]
        finally:
            c.rollback()


def _marked(name: str, item: str) -> Any:
    # `RP-nnn:fixed` is a scenario of an item still open in part: the part
    # fixed (`backlog` "Working an item" step 5).
    if item.endswith(":fixed"):
        return pytest.param(
            name, marks=pytest.mark.backlog_fixed(item.removesuffix(":fixed")), id=name
        )
    fixed = item in (
        "RP-1106",
        "RP-1322",
        "RP-1325",
        "RP-1552",
        "RP-1673",
        "RP-1674",
        "RP-1314",
        "RP-1417",
        "RP-1630",
        "RP-1495",
        "RP-1600",
        "RP-1601",
        "RP-1303",
        "RP-1574",
        "RP-1302",
        "RP-1159",
        "RP-1301",
        "RP-1545",
        "RP-1554",
        "RP-1555",
        "RP-1300",
        "RP-1547",
        "RP-1486",
        "RP-1490",
        "RP-1295",
        "RP-1461",
        "RP-1462",
        "RP-1464",
        "RP-1244",
        "RP-1446",
        "RP-1447",
        "RP-1243",
        "RP-1414",
        "RP-1242",
        "RP-1408",
        "RP-1409",
        "RP-1410",
        "RP-1411",
        "RP-1241",
        "RP-1386",
        "RP-1240",
        "RP-1245",
        "RP-1372",
        "RP-1373",
        "RP-1238",
        "RP-1239",
        "RP-1297",
        "RP-1354",
        "RP-1355",
        "RP-1173",
        "RP-1171",
        "RP-1346",
        "RP-1172",
        "RP-1166",
        "RP-1157",
        "RP-1139",
        "RP-1138",
        "RP-1137",
        "RP-1150",
        "RP-1307",
        "RP-1308",
        "RP-1147",
        "RP-1126",
        "RP-1292",
        "RP-1133",
        "RP-1294",
        "RP-1125",
        "RP-1124",
        "RP-1134",
        "RP-1129",
        "RP-1127",
        "RP-1121",
        "RP-1117",
        "RP-1108",
        "RP-1104",
        "RP-1103",
        "RP-1101",
        "RP-1027",
        "RP-1030",
        "RP-1071",
        "RP-1058",
        "RP-1056",
        "RP-1060",
        "RP-1061",
        "RP-1057",
        "RP-1038",
        "RP-1068",
        "RP-1039",
        "RP-1025",
        "RP-1035",
        "RP-1031",
        "RP-1029",
        "RP-981",
        "RP-967",
        "RP-1021",
        "RP-980",
        "RP-314",
        "RP-914",
        "RP-912",
        "RP-918",
        "RP-920",
        "RP-317",
        "RP-318",
        "RP-319",
        "RP-320",
        "RP-321",
        "RP-322",
        "RP-323",
        "RP-324",
        "RP-325",
        "RP-326",
        "RP-327",
        "RP-328",
        "RP-329",
        "RP-330",
        "RP-331",
        "RP-332",
        "RP-333",
        "RP-334",
        "RP-335",
        "RP-337",
        "RP-338",
        "RP-339",
        "RP-340",
        "RP-341",
        "RP-342",
        "RP-346",
        "RP-347",
        "RP-348",
        "RP-349",
        "RP-350",
        "RP-351",
        "RP-352",
        "RP-354",
        "RP-355",
        "RP-359",
        "RP-360",
        "RP-361",
        "RP-362",
        "RP-363",
        "RP-364",
        "RP-365",
        "RP-366",
        "RP-367",
        "RP-368",
        "RP-369",
        "RP-370",
        "RP-371",
        "RP-372",
        "RP-373",
        "RP-374",
        "RP-375",
        "RP-376",
        "RP-377",
        "RP-378",
        "RP-379",
        "RP-381",
        "RP-382",
        "RP-383",
        "RP-386",
        "RP-389",
        "RP-391",
        "RP-392",
        "RP-394",
        "RP-395",
        "RP-396",
        "RP-398",
        "RP-399",
        "RP-401",
        "RP-402",
        "RP-403",
        "RP-404",
        "RP-405",
        "RP-409",
        "RP-913",
        "RP-916",
        "RP-902",
        "RP-903",
        "RP-924",
        "RP-925",
        "RP-406",
        "RP-407",
        "RP-917",
        "RP-412",
        "RP-421",
        "RP-915",
        "RP-422",
    )
    mark = pytest.mark.backlog_fixed if fixed else pytest.mark.backlog
    return pytest.param(name, marks=mark(item), id=name)


def fresh_db(dsn: str) -> str:
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp314_costs")
        c.execute("create database rp314_costs")
    return dsn + " dbname=rp314_costs"


@pytest.mark.parametrize("name", [_marked(n, s[0]) for n, s in SCENARIOS.items()])
def test_plan(name: str, rust_pg: Any) -> None:
    _, setup, query, expected = SCENARIOS[name]
    assert run(fresh_db(_dsn(rust_pg)), setup, query) == expected


@pytest.mark.backlog("RP-1676")
def test_hash_memory_of_a_join_sorted_on_its_hashed_side(rust_pg: Any) -> None:
    """PostgreSQL 15.20 (a private cluster) prints 48kB for the Hash over
    `k5`; this server prints 44kB (RP-1676). Only that line is compared: the
    Sort's `Sort Method` is RP-1296's."""
    query = (
        "explain (analyze, costs off, timing off, summary off) "
        "select e5.c from e5 join k5 on e5.c = k5.c order by k5.b"
    )
    plan = run(fresh_db(_dsn(rust_pg)), _CLASS_JOINS, query)
    assert [line.strip() for line in plan if "Memory Usage" in line] == [
        "Buckets: 1024  Batches: 1  Memory Usage: 48kB"
    ]


@pytest.mark.backlog_fixed("RP-1162")
@pytest.mark.parametrize(
    ("query", "key"),
    [
        ("select upper(b), count(*) from e group by upper(b)", "upper(b)"),
        ("select a % 3, count(*) from e group by a % 3", "(a % 3)"),
        ("select b, a + 1, count(*) from e group by b, a + 1", "b, (a + 1)"),
    ],
)
def test_expression_group_key_is_printed(query: str, key: str, rust_pg: Any) -> None:
    """An expression GROUP BY key printed as its output name (`Group Key:
    upper`); PostgreSQL 15.20 prints the expression. These plans are still
    unpriced (RP-1310), so only the key's line is compared (RP-1162)."""
    plan = run(fresh_db(_dsn(rust_pg)), _ANALYSED, "explain " + query)
    assert plan[1] == f"  Group Key: {key}"


@pytest.mark.backlog_fixed("RP-1391")
@pytest.mark.parametrize(
    ("query", "top"),
    [
        (
            "select * from e join e e2 on e.a + 2 * 3 = e2.a",
            "Hash Join  (cost=27.50..57.50 rows=1000 width=14)",
        ),
        (
            "select * from e join e e2 on (e.a + 2 * 3)::bigint = e2.a",
            "Hash Join  (cost=27.50..58.75 rows=1000 width=14)",
        ),
    ],
)
def test_join_key_is_not_charged_for_a_folded_operator(query: str, top: str, rust_pg: Any) -> None:
    """A join key's `2 * 3` was charged as an operator a row; PostgreSQL
    15.20 (a private cluster) folds it before the plan is priced. The
    condition still prints it unfolded (RP-1391), so only the join's line
    is compared."""
    plan = run(fresh_db(_dsn(rust_pg)), _ANALYSED, "explain " + query)
    assert plan[0] == top


# Run in autocommit, as VACUUM cannot run in a transaction block.
_VACUUMED = [
    "create table k (a int primary key, b text)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create table n (a int, b int, c text)",
    "insert into n select g, g % 50, 'x' || (g % 7) from generate_series(1, 5000) g",
    "create index n_b on n (b)",
    "vacuum analyze k",
    "vacuum analyze n",
]

_ANALYZE = "explain (analyze, costs off, timing off, summary off) "


def run_autocommit(dsn: str, steps: list[str]) -> list[list[str]]:
    """Each statement's rows, in autocommit."""
    out = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for s in steps:
            cur = c.execute(s)
            out.append([str(r[0]) for r in cur] if cur.description else [])
    return out


@pytest.mark.backlog_fixed("RP-383")
def test_vacuum_sets_and_a_write_clears_the_visibility_map(rust_pg: Any) -> None:
    """VACUUM marked every page all-visible, so an index-only scan fetched
    no heap tuple; an insert cleared its page's bit, and a bitmap scan's
    pages grew with it -- PostgreSQL 15.19's answers on a fresh cluster."""
    steps = _VACUUMED + [
        _ANALYZE + "select a from k where a < 300",
        "insert into k values (1001, 'x')",
        _ANALYZE + "select a from k where a < 300",
        _ANALYZE + "select a from k where a > 990",
        "insert into n values (5001, 7, 'y')",
        _ANALYZE + "select * from n where b = 7",
        "update k set b = 'z' where a = 5",
        "vacuum k",
        _ANALYZE + "select a from k where a = 5",
    ]
    got = run_autocommit(fresh_db(_dsn(rust_pg)), steps)
    n = len(_VACUUMED)
    fetches = "Heap Fetches: {}"
    assert got[n] == [
        "Index Only Scan using k_pkey on k (actual rows=299 loops=1)",
        "  Index Cond: (a < 300)",
        "  " + fetches.format(0),
    ]
    assert got[n + 2][-1] == "  " + fetches.format(0)
    assert got[n + 3] == [
        "Index Only Scan using k_pkey on k (actual rows=11 loops=1)",
        "  Index Cond: (a > 990)",
        "  " + fetches.format(11),
    ]
    assert got[n + 5] == [
        "Bitmap Heap Scan on n (actual rows=101 loops=1)",
        "  Recheck Cond: (b = 7)",
        "  Heap Blocks: exact=28",
        "  ->  Bitmap Index Scan on n_b (actual rows=101 loops=1)",
        "        Index Cond: (b = 7)",
    ]
    assert got[n + 8] == [
        "Index Only Scan using k_pkey on k (actual rows=1 loops=1)",
        "  Index Cond: (a = 5)",
        "  " + fetches.format(0),
    ]


@pytest.mark.backlog_fixed("RP-385")
def test_an_index_only_scan_after_a_delete_and_vacuum(rust_pg: Any) -> None:
    """PostgreSQL 15.19 keeps the index-only scan of a table VACUUM saw
    shrink; this server printed a Seq Scan, as VACUUM marked a heap that
    lost rows as unmodelled."""
    steps = _VACUUMED + [
        "delete from k where a = 7",
        "vacuum k",
        _ANALYZE + "select a from k where a < 10",
    ]
    got = run_autocommit(fresh_db(_dsn(rust_pg)), steps)
    assert got[-1] == [
        "Index Only Scan using k_pkey on k (actual rows=8 loops=1)",
        "  Index Cond: (a < 10)",
        "  Heap Fetches: 0",
    ]


# Vacuumed and analysed, autovacuum off on both servers: every page is on
# the visibility map, so an index-only scan fetches no heap page.
_CHAIN_VACUUMED = [
    "create table p20 (a int primary key, b int, c text) with (autovacuum_enabled = false)",
    "insert into p20 select g, g % 5, 'c' || (g % 7) from generate_series(1, 20) g",
    "create table i3000 (a int primary key, b int, c text) with (autovacuum_enabled = false)",
    "create index i3000_b on i3000 (b)",
    "insert into i3000 select g, g % 50, 'c' || (g % 17) from generate_series(1, 3000) g",
    "create table n300 (a int, b int, c text) with (autovacuum_enabled = false)",
    "insert into n300 select case when g % 4 = 0 then null else g end, g % 20, 'c'"
    " from generate_series(1, 300) g",
    "vacuum analyze p20",
    "vacuum analyze i3000",
    "vacuum analyze n300",
]


@pytest.mark.backlog_fixed("RP-1059")
def test_a_chain_over_never_analysed_tables_draws_its_filtered_scan(rust_pg: Any) -> None:
    """A three-table chain over tables never analysed printed the index scan
    the storage engine picks for `y`'s WHERE, not the sequential scan the
    join order search priced. The plan is a private PostgreSQL 15.20
    cluster's (2026-11-30, RP-1059 (3)). In autocommit: with the tables
    created in the same transaction, the sequential scan was printed."""
    steps = _UNANALYSED_CHAIN + [
        "explain (costs off) select x.b from p20 x join i3000 y on y.a = x.a "
        "join i3000 z on x.b = z.b where y.b > 20"
    ]
    assert run_autocommit(fresh_db(_dsn(rust_pg)), steps)[-1] == [
        "Hash Join",
        "  Hash Cond: (z.b = x.b)",
        "  ->  Seq Scan on i3000 z",
        "  ->  Hash",
        "        ->  Hash Join",
        "              Hash Cond: (x.a = y.a)",
        "              ->  Seq Scan on p20 x",
        "              ->  Hash",
        "                    ->  Seq Scan on i3000 y",
        "                          Filter: (b > 20)",
    ]


@pytest.mark.backlog_fixed("RP-1059")
@pytest.mark.parametrize(
    ("query", "count", "digest"),
    [
        (
            "select concat_ws(',', x.b, z.b, z.c) from k1000 x "
            "join h3000 y on y.a = x.b join i3000 z on z.a = x.b",
            975,
            "38dd29b7c1a0354af4923f6f937aa54bc211cc9e8aecf903f587aac7bca86131",
        ),
        (
            "select concat_ws(',', x.a, y.c, z.c) from p20 x "
            "join i3000 y on y.b = x.a join k1000 z on z.a = y.b",
            1200,
            "f5fdbbcd0ab6deedbec1d5878693156410c9e01c8fb10f1739689092da720102",
        ),
    ],
    ids=["memoize", "join filter"],
)
def test_a_chains_probed_nested_loop_returns_its_rows_in_order(
    rust_pg: Any, query: str, count: int, digest: str
) -> None:
    """A three-table chain PostgreSQL runs as a nested loop over a scan
    parameterized by the outer row ran as a hash or merge join here, its
    rows in another order. The digests of every row in order are a private
    PostgreSQL 15.20 cluster's (2026-11-30, RP-1059 (2))."""
    rows = run(fresh_db(_dsn(rust_pg)), _ANALYSED_PROBED, query)
    assert len(rows) == count
    assert hashlib.sha256("\n".join(rows).encode()).hexdigest() == digest


@pytest.mark.backlog_fixed("RP-1059")
def test_a_merge_right_join_reads_a_chains_pair_in_order(rust_pg: Any) -> None:
    """A Merge Right Join atop a three-table chain reads the pair in its
    merge join's order, under a Materialize. The search ran that pair as a
    hash join, and the 15,000 rows came back in an order PostgreSQL has
    none of from row 30 on. The plan and the digest of every row in order
    are a private PostgreSQL 15.20 cluster's (2026-11-30, RP-1059)."""
    off = " with (autovacuum_enabled = false)"
    tables = "from h3000 x left join k1000 y on y.b = x.b join p20 z on z.b = x.b"
    setup = [
        "create table h3000 (a int, b int)" + off,
        "insert into h3000 select g, g % 100 from generate_series(1, 3000) g",
        "create table k1000 (a int primary key, b int)" + off,
        "insert into k1000 select g, g % 40 from generate_series(1, 1000) g",
        "create table p20 (a int primary key, b int)" + off,
        "insert into p20 select g, g % 5 from generate_series(1, 20) g",
    ]
    steps = setup + [
        f"explain (costs off) select z.a, y.a, z.b {tables}",
        f"select concat_ws(',', z.a, y.a, z.b) {tables}",
    ]
    plan, rows = run_autocommit(fresh_db(_dsn(rust_pg)), steps)[len(setup) :]
    assert plan == [
        "Merge Right Join",
        "  Merge Cond: (y.b = x.b)",
        "  ->  Sort",
        "        Sort Key: y.b",
        "        ->  Seq Scan on k1000 y",
        "  ->  Materialize",
        "        ->  Merge Join",
        "              Merge Cond: (z.b = x.b)",
        "              ->  Sort",
        "                    Sort Key: z.b",
        "                    ->  Seq Scan on p20 z",
        "              ->  Sort",
        "                    Sort Key: x.b",
        "                    ->  Seq Scan on h3000 x",
    ]
    assert len(rows) == 15000
    digest = hashlib.sha256("\n".join(rows).encode()).hexdigest()
    assert digest == "dea97c282bf95282e276292660110e964b1180742a80bb4e24fe856373ca6eeb"


@pytest.mark.backlog_fixed("RP-1059")
def test_a_three_way_chain_over_vacuumed_tables(rust_pg: Any) -> None:
    """A three-table chain over vacuumed tables, as a private PostgreSQL
    15.20 cluster plans it (2026-11-28, RP-1059): `z` merged with `x`
    through an index-only scan of `i3000_pkey`, which reads no heap page,
    and that pair hashed under `y`, the rows in that plan's order. The
    search ties that plan with a merge join of `(x join y)` and `z` on
    total cost; PostgreSQL keeps the hash join, whose startup is lower,
    as a merge's order is of no use at the top of the chain. A side whose
    WHERE reads a column its index lacks is no index-only scan: `y`
    stays a Seq Scan below the filtered chain."""
    steps = _CHAIN_VACUUMED + [
        "explain (costs off) select y.c, x.c, y.a from p20 x join n300 y on x.b = y.a "
        "join i3000 z on z.a = x.b",
        "select concat_ws(',', y.c, x.c, y.a) from p20 x join n300 y on x.b = y.a "
        "join i3000 z on z.a = x.b",
        "explain (costs off) select z.c from p20 x left join i3000 y on x.a = y.b "
        "join n300 z on z.a = x.b where y.c <> 'c1'",
    ]
    got = run_autocommit(fresh_db(_dsn(rust_pg)), steps)[len(_CHAIN_VACUUMED) :]
    assert got[0] == [
        "Hash Join",
        "  Hash Cond: (y.a = x.b)",
        "  ->  Seq Scan on n300 y",
        "  ->  Hash",
        "        ->  Merge Join",
        "              Merge Cond: (z.a = x.b)",
        "              ->  Index Only Scan using i3000_pkey on i3000 z",
        "              ->  Sort",
        "                    Sort Key: x.b",
        "                    ->  Seq Scan on p20 x",
    ]
    assert got[1] == [
        "c,c2,1",
        "c,c1,1",
        "c,c6,1",
        "c,c4,1",
        "c,c5,2",
        "c,c3,2",
        "c,c2,2",
        "c,c0,2",
        "c,c4,3",
        "c,c3,3",
        "c,c6,3",
        "c,c1,3",
    ]
    assert got[2] == [
        "Hash Join",
        "  Hash Cond: (y.b = x.a)",
        "  ->  Seq Scan on i3000 y",
        "        Filter: (c <> 'c1'::text)",
        "  ->  Hash",
        "        ->  Hash Join",
        "              Hash Cond: (z.a = x.b)",
        "              ->  Seq Scan on n300 z",
        "              ->  Hash",
        "                    ->  Seq Scan on p20 x",
    ]


# Analysed, never vacuumed: every page is left off the visibility map, so
# an index-only scan fetches the heap for each index tuple it reads.
# Autovacuum is off for both tables, as PostgreSQL's own regression tests
# keep it from the tables whose dead versions they count: `n`'s 5,000
# inserts pass the insert threshold (1,000 + 0.2 x 5,000), and a launcher
# wake mid-test vacuumed `n` on CI (#3109, 2026-11-28), so the second bitmap
# scan read 100 index entries where the test asks for the dead ones too.
# PostgreSQL 15.20 and this server print the same plans with it off.
_UNVACUUMED = [
    "create table k (a int primary key, b text) with (autovacuum_enabled = false)",
    "insert into k select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze k",
    "create table n (a int, b int, c text) with (autovacuum_enabled = false)",
    "insert into n select g, g % 50, 'x' || (g % 7) from generate_series(1, 5000) g",
    "create index n_b on n (b)",
    "analyze n",
]


@pytest.mark.backlog_fixed("RP-384")
def test_scan_counters_over_dead_versions(rust_pg: Any) -> None:
    """A dead version's index entry is read until VACUUM removes it or a
    scan marks it dead to all, as PostgreSQL 15.20 counts it on a fresh
    cluster: the first index-only scan after a committed update fetched
    both versions (`Heap Fetches: 2`) and marked the dead one, the next
    fetched one; a Bitmap Index Scan returned the dead entries too, which
    no bitmap scan marks; and an index scan's Filter saw only the live
    rows its fetches returned. Each counter printed bare while the heap
    held a dead version."""
    steps = _UNVACUUMED + [
        "update k set b = 'z' where a = 5",
        _ANALYZE + "select a from k where a = 5",
        _ANALYZE + "select a from k where a = 5",
        "delete from k where a = 30",
        _ANALYZE + "select * from k where a between 25 and 35 and b = 'v1'",
        "update n set c = 'q' where b = 7 and a < 100",
        _ANALYZE + "select * from n where b = 7",
        _ANALYZE + "select * from n where b = 7",
        "update n set b = 9 where b = 7 and a < 300",
        _ANALYZE + "select * from n where b = 7",
        _ANALYZE + "select * from n where b = 7 or b = 9",
    ]
    got = run_autocommit(fresh_db(_dsn(rust_pg)), steps)[len(_UNVACUUMED) :]
    assert got[1] == [
        "Index Only Scan using k_pkey on k (actual rows=1 loops=1)",
        "  Index Cond: (a = 5)",
        "  Heap Fetches: 2",
    ]
    assert got[2] == [
        "Index Only Scan using k_pkey on k (actual rows=1 loops=1)",
        "  Index Cond: (a = 5)",
        "  Heap Fetches: 1",
    ]
    assert got[4] == [
        "Index Scan using k_pkey on k (actual rows=1 loops=1)",
        "  Index Cond: ((a >= 25) AND (a <= 35))",
        "  Filter: (b = 'v1'::text)",
        "  Rows Removed by Filter: 9",
    ]
    bitmap = [
        "Bitmap Heap Scan on n (actual rows=100 loops=1)",
        "  Recheck Cond: (b = 7)",
        "  Heap Blocks: exact=28",
        "  ->  Bitmap Index Scan on n_b (actual rows=102 loops=1)",
        "        Index Cond: (b = 7)",
    ]
    assert got[6] == bitmap
    assert got[7] == bitmap
    assert got[9] == [
        "Bitmap Heap Scan on n (actual rows=94 loops=1)",
        "  Recheck Cond: (b = 7)",
        "  Heap Blocks: exact=28",
        "  ->  Bitmap Index Scan on n_b (actual rows=102 loops=1)",
        "        Index Cond: (b = 7)",
    ]
    assert got[10] == [
        "Bitmap Heap Scan on n (actual rows=200 loops=1)",
        "  Recheck Cond: ((b = 7) OR (b = 9))",
        "  Heap Blocks: exact=28",
        "  ->  BitmapOr (actual rows=0 loops=1)",
        "        ->  Bitmap Index Scan on n_b (actual rows=102 loops=1)",
        "              Index Cond: (b = 7)",
        "        ->  Bitmap Index Scan on n_b (actual rows=106 loops=1)",
        "              Index Cond: (b = 9)",
    ]


@pytest.mark.backlog_fixed("RP-1120")
def test_a_range_index_scan_marks_dead_entries(rust_pg: Any) -> None:
    """PostgreSQL 15.20's index scan of a range marks the entries of the
    versions it finds dead to all (`_bt_killitems`), so the index-only scan
    after it fetches only the live rows' heap tuples; this server's
    executor took the range for a bitmap scan, which marked nothing, and
    the second scan fetched the dead versions too (`Heap Fetches: 10`).
    The executor now reads the scan EXPLAIN prints for an analysed table."""
    steps = _UNVACUUMED[:3] + [
        "update k set b = 'y' where a between 10 and 12",
        _ANALYZE + "select * from k where a between 8 and 14",
        _ANALYZE + "select a from k where a between 8 and 14",
    ]
    got = run_autocommit(fresh_db(_dsn(rust_pg)), steps)
    assert got[-2] == [
        "Index Scan using k_pkey on k (actual rows=7 loops=1)",
        "  Index Cond: ((a >= 8) AND (a <= 14))",
    ]
    assert got[-1] == [
        "Index Only Scan using k_pkey on k (actual rows=7 loops=1)",
        "  Index Cond: ((a >= 8) AND (a <= 14))",
        "  Heap Fetches: 7",
    ]


@pytest.mark.backlog_fixed("RP-926")
def test_a_wide_range_over_a_weakly_correlated_index(rust_pg: Any) -> None:
    """PostgreSQL 15.19 scans the heap for a range of 290 of 1,000 rows of
    a column `g % 100` under a non-unique index; this server printed the
    index scan it read, unpriced, once the table was committed: where the
    cost model chose the sequential scan, EXPLAIN kept the storage's node."""
    steps = [
        "create table k2 (x int, y int)",
        "insert into k2 select g, g % 100 from generate_series(1, 1000) g",
        "create index k2_y_idx on k2 (y)",
        "analyze k2",
        "explain select * from k2 where y > 70",
    ]
    got = run_autocommit(fresh_db(_dsn(rust_pg)), steps)
    assert got[-1] == [
        "Seq Scan on k2  (cost=0.00..17.50 rows=290 width=8)",
        "  Filter: (y > 70)",
    ]


if __name__ == "__main__":
    for name, (_, setup, query, expected) in SCENARIOS.items():
        got = run(fresh_db(sys.argv[1]), setup, query)
        if got != expected:
            print(f"{name}: {got!r}")


@pytest.mark.backlog_fixed("RP-390")
def test_a_chains_lower_hash_join_is_counted(rust_pg: Any) -> None:
    """A nested loop over a lower Hash Join counted it: the Hash Join's
    rows, its scans' and its Hash's buckets, and the top join's removed
    pairs, as PostgreSQL 15.19 prints them (they printed bare). The top
    join's inner Materialize is the chain's pricing, still open (RP-390's
    `test_plan[analyze of a nested loop over a hash join]`)."""
    _, setup, query, expected = SCENARIOS["analyze of a nested loop over a hash join"]
    got = run(fresh_db(_dsn(rust_pg)), setup, query)
    assert got[:9] == expected[:9]


_INEQUALITY_CHAIN = "select e.a, e3.a, zs.a from e join e e3 on e.a < e3.a join zs on e3.a > zs.a"


def _first_rows(dsn: str, query: str, n: int) -> list[tuple[Any, ...]]:
    with psycopg.connect(dsn) as c:
        try:
            for s in _ANALYSED_SMALL:
                c.execute(s)
            return c.execute(query).fetchmany(n)
        finally:
            c.rollback()


@pytest.mark.backlog_fixed("RP-919")
def test_a_chain_of_inequality_joins_runs_in_the_searched_order(rust_pg: Any) -> None:
    """PostgreSQL 15.19 runs the chain as `(e3 x zs) x e`, so its first rows
    are those of e3's 2 and 3 against every e below them; the tables joined
    as written, e outermost."""
    rows = _first_rows(fresh_db(_dsn(rust_pg)), _INEQUALITY_CHAIN, 5)
    assert rows == [(1, 2, 1), (1, 3, 1), (2, 3, 1), (1, 3, 2), (2, 3, 2)]


@pytest.mark.backlog_fixed("RP-919")
def test_a_chain_of_inequality_joins_under_a_limit(rust_pg: Any) -> None:
    """PostgreSQL 15.19 keeps the same order under a LIMIT (`e.a` of the
    first five rows 1, 1, 2, 1, 2); a LIMIT's search, which weighs startup
    costs, was not run for a chain without equalities, and the tables
    joined as written."""
    rows = _first_rows(fresh_db(_dsn(rust_pg)), _INEQUALITY_CHAIN + " limit 5", 5)
    assert [r[0] for r in rows] == [1, 1, 2, 1, 2]


@pytest.mark.backlog_fixed("RP-919")
def test_a_bushy_chain_runs_each_loop_outer_first(rust_pg: Any) -> None:
    """PostgreSQL 15.19 runs the bushy chain's `e4 join zs` with `e4` as
    the loop's outer, so past the first rows (`limit 7 offset 3`) the
    pairs come `e4` by `e4`; the two-table join ran its written left,
    `zs`, as the outer while EXPLAIN printed `e4` first."""
    query = (
        "select e.a, e3.a, zs.a, e4.a from e join e e3 on e.a < e3.a"
        " join zs on e3.a > zs.a join e e4 on e4.a < zs.a limit 7 offset 3"
    )
    rows = _first_rows(fresh_db(_dsn(rust_pg)), query, 7)
    assert rows == [
        (1, 4, 3, 2),
        (1, 5, 2, 1),
        (1, 5, 3, 1),
        (1, 5, 4, 1),
        (1, 5, 3, 2),
        (1, 5, 4, 2),
        (1, 5, 4, 3),
    ]


@pytest.mark.backlog_fixed("RP-919")
def test_a_bushy_chain_whose_on_splits_runs_each_clause_where_it_lands(
    rust_pg: Any,
) -> None:
    """PostgreSQL 15.19 runs `e4.a < zs.a` on the lower `e4 join zs` and
    `e4.a > e.a` with `e3.a > zs.a` on the top join, so `limit 7 offset 3`
    returns these rows; the chain ran in its written order, an ON whole
    on one join, and did not finish."""
    query = (
        "select e.a, e3.a, zs.a, e4.a from e join e e3 on e.a < e3.a"
        " join zs on e3.a > zs.a join e e4 on e4.a < zs.a and e4.a > e.a"
        " limit 7 offset 3"
    )
    rows = _first_rows(fresh_db(_dsn(rust_pg)), query, 7)
    assert rows == [
        (1, 5, 4, 3),
        (1, 6, 3, 2),
        (1, 6, 4, 2),
        (1, 6, 5, 2),
        (1, 6, 4, 3),
        (1, 6, 5, 3),
        (1, 6, 5, 4),
    ]


@pytest.mark.backlog_fixed("RP-978")
def test_vacuumed_parameterized_inner_reads_index_only(rust_pg: Any) -> None:
    """A parameterized nested loop's inner, reading no column but its key,
    was read index-only, its heap fetches cut by the visibility map
    VACUUM set -- PostgreSQL 15.19's plan on a fresh cluster."""
    steps = _ANALYSED + [
        "vacuum k",
        "vacuum e",
        "explain select e.b from e join k on k.a = e.a where e.a > 998",
    ]
    assert run_autocommit(fresh_db(_dsn(rust_pg)), steps)[-1] == [
        "Nested Loop  (cost=0.28..26.09 rows=2 width=3)",
        "  ->  Seq Scan on e  (cost=0.00..17.50 rows=2 width=7)",
        "        Filter: (a > 998)",
        "  ->  Index Only Scan using k_pkey on k  (cost=0.28..4.29 rows=1 width=4)",
        "        Index Cond: (a = e.a)",
    ]


_NEVER_ANALYSED_N = [
    "create table n (a int, b text)",
    "insert into n select g, 'v' || (g % 10) from generate_series(1, 300) g",
    "insert into n values (null, 'vx'), (null, null)",
]


@pytest.mark.backlog_fixed("RP-1297")
@pytest.mark.parametrize(
    ("query", "count", "first", "last"),
    [
        (
            "select e.a, e2.a from n e full join n e2 on e.a + 1 = e2.a - 1",
            306,
            [(None, 1), (None, 2), (1, 3), (2, 4), (3, 5), (4, 6)],
            [(None, None), (None, None), (299, None), (300, None), (None, None), (None, None)],
        ),
        (
            "select e.a, e2.a from n e full join n e2 on e.a = e2.a * 2",
            454,
            [(1, None), (2, 1), (3, None), (4, 2), (5, None), (6, 3)],
            [(None, 297), (None, 298), (None, 299), (None, 300), (None, None), (None, None)],
        ),
    ],
)
def test_full_join_on_an_expression_key_returns_the_merges_order(
    query: str, count: int, first: list[Any], last: list[Any], rust_pg: Any
) -> None:
    """A FULL join on an expression key over a table never analysed ran as
    a nested loop, each left row with its matches and the right rows
    nothing matched last; PostgreSQL 15.20 (a private cluster) runs the
    Merge Full Join its EXPLAIN prints, an inner row nothing matched
    emitted once the outer key passes it and each NULL key where its
    scan reaches it (RP-1297)."""
    with psycopg.connect(fresh_db(_dsn(rust_pg))) as c:
        try:
            for s in _NEVER_ANALYSED_N:
                c.execute(s)
            rows = c.execute(query).fetchall()
        finally:
            c.rollback()
    assert (len(rows), rows[:6], rows[-6:]) == (count, first, last)
