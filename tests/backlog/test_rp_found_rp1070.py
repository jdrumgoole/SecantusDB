"""Gap tests of divergences found while working RP-1070 (EXPLAIN over an
indexed `=` ANDed with a filter), on a `char(5)` column:

- An `IN` list's array was printed as `ARRAY['x1'::bpchar, ...]` where
  `eval_const_expressions` folds it to one array constant,
  `'{x1,x2}'::bpchar[]` (RP-1311, fixed).
- An `ARRAY[...]::bpchar[]` written as such was printed unfolded,
  `ARRAY['x1'::bpchar, 'x2'::bpchar]` (RP-1312, fixed).
- A range against a constant with trailing blanks was estimated from the
  constant trimmed, where `convert_string_datum` reads the datum as
  written: 981 rows where 15.20 estimates 982 (RP-1313, fixed).

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8
(2026-11-29) over the same 2,000 analysed rows.

And, measured the same way on 2026-11-30, while a text key's correlation
was made to price its index scans (each test names its table's rows):

- A unique index's size was modelled as if its keys had been inserted in
  order, where the B-tree model holds its real pages (RP-1498, fixed).
- EXPLAIN did not price a comparison of an indexed `name` column, and a
  `name` index was sized with 64-byte keys where `name_ops` keeps a
  `cstring` (RP-1499, fixed). It did not price one of a column under an
  ICU collation (RP-1500, fixed), or an indexed array's `=` ANDed with
  a filter (RP-1501, fixed), and does not price a join filter on an
  indexed string key (RP-1502; its hash join of keys of two collations,
  fixed). It did not price a GROUP BY of an indexed text column
  (RP-1503, fixed).

And, measured the same way on 2026-12-02 while working RP-1499:

- A `name` column's `IN` list was printed unfolded (RP-1803, fixed).
- An indexed `= ANY` of an array prints its condition as a Filter
  (RP-1804).

And, measured the same way on 2026-12-02 while working RP-1501, over an
indexed `int[]` column holding `array[i%100, 1]`:

- `ARRAY[1, 1] = t` was not priced (RP-1813, fixed), and an unindexed
  array's `=` was printed before the scan's other quals (RP-1814, fixed).
- A Sort or Aggregate over its `=` is not priced (RP-1815), an `IN` list
  of arrays is one Bitmap Index Scan where 15.20 builds a BitmapOr
  (RP-1816), a two-dimensional constant is printed unfolded (RP-1817),
  and `t = ARRAY[b, 1]` is not priced (RP-1818).

And, measured the same way on 2026-12-02 while working RP-1500, over a
column under the ICU collation `en-x-icu`:

- `pg_statistic` recorded its slots under the default collation
  (RP-1805, fixed).
- A range over it is not priced (RP-1806), and its index serves a
  comparison under another collation (RP-1807).

And, measured the same way on 2026-12-03 while working RP-1502:

- A semi join of keys of two collations is unpriced, its key not
  relabelled (RP-1819).
- A Sort Key under a non-default collation does not name it (RP-1820).
- 42P22 for two conflicting implicit collations was sent without its
  hint (RP-1821, fixed).
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _plans(dsn: str, queries: list[str]) -> list[list[str]]:
    t = f"cr_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (c char(5), b int)")
        try:
            c.execute(f"insert into {t} select 'x'||i, i from generate_series(1, 2000) i")
            c.execute(f"analyze {t}")
            return [
                [r[0] for r in c.execute(f"explain {q.format(t=t)}").fetchall()] for q in queries
            ]
        finally:
            c.execute(f"drop table {t}")


@pytest.mark.backlog_fixed("RP-1311")
def test_explain_folds_a_bpchar_in_list(dsn: str) -> None:
    """A `char(n)` column's `IN` / `NOT IN` list was folded to one array
    constant, its blanks and NULLs printed as `array_out` prints them."""
    plans = _plans(
        dsn,
        [
            "select b from {t} where c in ('x1','x2 ')",
            "select b from {t} where c not in ('x1','x2')",
            "(costs off) select b from {t} where c in ('x1', null)",
        ],
    )
    # 15.20.
    assert [p[1:] for p in plans] == [
        ["  Filter: (c = ANY ('{x1,\"x2 \"}'::bpchar[]))"],
        ["  Filter: (c <> ALL ('{x1,x2}'::bpchar[]))"],
        ["  Filter: (c = ANY ('{x1,NULL}'::bpchar[]))"],
    ]
    assert plans[0][0].endswith("(cost=0.00..36.00 rows=2 width=4)")
    assert plans[1][0].endswith("(cost=0.00..36.00 rows=1998 width=4)")


@pytest.mark.backlog_fixed("RP-1312")
def test_explain_folds_an_array_cast_to_bpchar(dsn: str) -> None:
    """`= any(array[...]::bpchar[])` was printed as the ARRAY it was built
    as, where `eval_const_expressions` folds it to one array constant."""
    [plan] = _plans(dsn, ["select b from {t} where c = any(array['x1','x2']::bpchar[])"])
    # 15.20.
    assert plan[1:] == ["  Filter: (c = ANY ('{x1,x2}'::bpchar[]))"]


@pytest.mark.backlog_fixed("RP-1313")
def test_range_estimate_reads_the_constant_as_written(dsn: str) -> None:
    """The constant's trailing blanks, which place it in its histogram
    bin, were dropped: 981 rows."""
    [plan] = _plans(dsn, ["select b from {t} where c >= 'x19  '"])
    # 15.20.
    assert plan == [
        plan[0].split("  (")[0] + "  (cost=0.00..36.00 rows=982 width=4)",
        "  Filter: (c >= 'x19  '::bpchar)",
    ]


def _explain(dsn: str, tables: dict[str, list[str]], query: str) -> list[str]:
    """`query`'s EXPLAIN over `tables` (each name's setup, then ANALYZE);
    `{a}` and `{b}` are the tables' names, shown as `a` and `b`."""
    names = {k: f"{k}_{uuid.uuid4().hex[:8]}" for k in tables}
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            for k, setup in tables.items():
                for stmt in setup:
                    c.execute(stmt.format(t=names[k]))
                c.execute(f"analyze {names[k]}")
            lines = [r[0] for r in c.execute(f"explain {query.format(**names)}").fetchall()]
        finally:
            for name in names.values():
                c.execute(f"drop table if exists {name}")
    for k, name in names.items():
        lines = [line.replace(name, k) for line in lines]
    return lines


_SHUFFLED = [
    "create table {t} (a int primary key, b int)",
    "insert into {t} select (i * 7919) % 5003, i from generate_series(1, 5000) i",
]


@pytest.mark.backlog_fixed("RP-1498")
def test_a_unique_index_is_priced_at_its_real_size(dsn: str) -> None:
    """A unique index whose keys were not inserted in order has fuller or
    emptier leaves than `btree_size` assumes, and its scans were priced
    from that size: the B-tree model's pages are PostgreSQL's."""
    ranged = _explain(dsn, {"a": _SHUFFLED}, "select b from {a} where a < 500 and b < 0")
    # 15.20.
    assert ranged == [
        "Bitmap Heap Scan on a  (cost=16.03..46.51 rows=1 width=4)",
        "  Recheck Cond: (a < 500)",
        "  Filter: (b < 0)",
        "  ->  Bitmap Index Scan on a_pkey  (cost=0.00..16.02 rows=499 width=0)",
        "        Index Cond: (a < 500)",
    ]
    ordered = _explain(dsn, {"a": _SHUFFLED}, "select b from {a} order by a limit 10")
    assert ordered == [
        "Limit  (cost=0.28..0.78 rows=10 width=8)",
        "  ->  Index Scan using a_pkey on a  (cost=0.28..251.28 rows=5000 width=8)",
    ]


_TEXT_PK = [
    "create table {t} (a text primary key, b int)",
    "insert into {t} select 'x'||i, i from generate_series(1, 2000) i",
]
_C_TEXT = [
    'create table {t} (t text collate "C", b int)',
    "create index on {t}(t)",
    "insert into {t} select 'x'||lpad(i::text, 5, '0'), i from generate_series(1, 5000) i",
]
_TWO_COLLATIONS = "select {a}.b from {a} join {b} on {a}.a = {b}.t where {b}.b = 5"


@pytest.mark.backlog_fixed("RP-1070")
def test_a_join_never_probes_an_index_of_another_collation(dsn: str) -> None:
    """A join under `"C"` cannot read a default-collation index
    (`IndexCollMatchesExprColl`): 15.20's plan is a Hash Join, never a
    nested loop probing the text primary key."""
    plan = _explain(dsn, {"a": _TEXT_PK, "b": _C_TEXT}, "(costs off) " + _TWO_COLLATIONS)
    # 15.20.
    assert plan[0] == "Hash Join"
    assert plan[2:] == [
        "  ->  Seq Scan on a",
        "  ->  Hash",
        "        ->  Seq Scan on b",
        "              Filter: (b = 5)",
    ]


@pytest.mark.backlog_fixed("RP-1499")
def test_explain_prices_an_indexed_name_column(dsn: str) -> None:
    """A `name` column's comparison was estimated from its statistics: its
    two hundred repeating values overflow the MCV list, but its keys order
    bytewise, as ANALYZE sorted them, so the list's contents are known."""
    plan = _explain(
        dsn,
        {
            "a": [
                "create table {t} (n name, b int)",
                "create index {t}_n on {t}(n)",
                "insert into {t} select 'n'||(i%200), i from generate_series(1, 2000) i",
            ]
        },
        "select b from {a} where n = 'n1' and b < 0",
    )
    # 15.20.
    assert plan == [
        "Bitmap Heap Scan on a  (cost=4.35..24.30 rows=1 width=4)",
        "  Recheck Cond: (n = 'n1'::name)",
        "  Filter: (b < 0)",
        "  ->  Bitmap Index Scan on a_n  (cost=0.00..4.35 rows=10 width=0)",
        "        Index Cond: (n = 'n1'::name)",
    ]


_NAME_INDEXES = [
    ("(n name, b int)", "n", "'n'||(i%200), i", 2000),
    ("(n name, b int)", "n", "'n'||lpad(i::text, 40, '0'), i", 5000),
    ("(n name, b int)", "n, b", "'n'||(i%50), i", 3000),
    ("(n name, b int)", "b) include (n", "'n'||(i%50), i", 3000),
]


@pytest.mark.backlog_fixed("RP-1499")
def test_a_name_index_keeps_cstring_keys(dsn: str) -> None:
    """A `name` key column's index tuple held the 64-byte `name` where
    `name_ops`' `opckeytype` keeps a `cstring`, its bytes and a NUL; an
    INCLUDE column keeps its own type."""
    sizes = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for cols, ix, sel, n in _NAME_INDEXES:
            t = f"ni_{uuid.uuid4().hex[:8]}"
            c.execute(f"create table {t} {cols}")
            try:
                c.execute(f"create index {t}_i on {t}({ix})")
                c.execute(f"insert into {t} select {sel} from generate_series(1, {n}) i")
                c.execute(f"analyze {t}")
                row = c.execute(
                    f"select relpages, pg_relation_size(oid) from pg_class where relname = '{t}_i'"
                ).fetchone()
                sizes.append(row)
            finally:
                c.execute(f"drop table {t}")
    # 15.20.
    assert sizes == [(5, 40960), (44, 360448), (16, 131072), (37, 303104)]


@pytest.mark.backlog_fixed("RP-1803")
def test_explain_folds_a_name_in_list(dsn: str) -> None:
    """A `name` column's `IN` list was printed as `ARRAY['n1'::name, ...]`
    where `eval_const_expressions` folds it to one array constant, each
    member as `namein` keeps it (at most 63 bytes, clipped at a character
    boundary)."""
    long = "x" * 70
    wide = "a" * 62 + "\u00e9z"
    setup = {
        "a": [
            "create table {t} (n name, b int)",
            "create index {t}_n on {t}(n)",
            "insert into {t} select 'n'||(i%200), i from generate_series(1, 2000) i",
        ]
    }
    plans = [
        _explain(dsn, setup, q)
        for q in [
            "select b from {a} where n in ('n1', 'n2')",
            "(costs off) select b from {a} where n not in ('n1', 'n2')",
            f"(costs off) select b from {{a}} where n in ('{long}', null)",
            f"(costs off) select b from {{a}} where n in ('{wide}', 'a\"b', '')",
        ]
    ]
    # 15.20.
    assert plans[0] == [
        "Bitmap Heap Scan on a  (cost=8.71..34.10 rows=20 width=4)",
        "  Recheck Cond: (n = ANY ('{n1,n2}'::name[]))",
        "  ->  Bitmap Index Scan on a_n  (cost=0.00..8.71 rows=20 width=0)",
        "        Index Cond: (n = ANY ('{n1,n2}'::name[]))",
    ]
    assert plans[1] == ["Seq Scan on a", "  Filter: (n <> ALL ('{n1,n2}'::name[]))"]
    assert plans[2][1] == f"  Recheck Cond: (n = ANY ('{{{'x' * 63},NULL}}'::name[]))"
    assert plans[3][1] == f'  Recheck Cond: (n = ANY (\'{{{"a" * 62},"a\\"b",""}}\'::name[]))'


@pytest.mark.backlog_fixed("RP-1804")
def test_explain_any_of_an_array_is_an_index_cond(dsn: str) -> None:
    """An indexed `= ANY` of an array is the Bitmap Heap Scan's Recheck
    Cond and its Bitmap Index Scan's Index Cond, as the same IN list's is."""
    setup = {
        "a": [
            "create table {t} (n int, b int)",
            "create index {t}_n on {t}(n)",
            "insert into {t} select i%200, i from generate_series(1, 2000) i",
        ]
    }
    # 15.20, for each spelling.
    for q in [
        "select b from {a} where n = any(array[1,2]::int[])",
        "select b from {a} where n = any(array[1,2])",
        "select b from {a} where n = any('{{1,2}}'::int[])",
    ]:
        assert _explain(dsn, setup, q) == [
            "Bitmap Heap Scan on a  (cost=8.71..17.96 rows=20 width=4)",
            "  Recheck Cond: (n = ANY ('{1,2}'::integer[]))",
            "  ->  Bitmap Index Scan on a_n  (cost=0.00..8.71 rows=20 width=0)",
            "        Index Cond: (n = ANY ('{1,2}'::integer[]))",
        ], q


@pytest.mark.backlog_fixed("RP-1500")
def test_explain_prices_an_icu_collated_column(dsn: str) -> None:
    """A text column under an ICU collation was an unpriced Seq Scan: its
    `=` compared sort keys, which no index served, and its correlation,
    measured in byte order, was not trusted."""
    plan = _explain(
        dsn,
        {
            "a": [
                'create table {t} (t text collate "en-x-icu", b int)',
                "create index {t}_t on {t}(t)",
                "insert into {t} select 'x'||(i%100), i from generate_series(1, 2000) i",
            ]
        },
        "select b from {a} where t = 'x1' and b < 0",
    )
    # 15.20.
    assert plan == [
        "Bitmap Heap Scan on a  (cost=4.43..13.73 rows=1 width=4)",
        "  Recheck Cond: (t = 'x1'::text)",
        "  Filter: (b < 0)",
        "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
        "        Index Cond: (t = 'x1'::text)",
    ]


# 2,030 rows of a text column under an ICU collation, indexed: 100 values
# twenty times each and ten one-letter words three times each, so that more
# values repeat than the MCV list's 100 hold.
_ICU_MIXED = [
    'create table {t} (t text collate "en-x-icu", b int)',
    "create index {t}_t on {t}(t)",
    "insert into {t} select 'x'||(i%100), i from generate_series(1, 2000) i",
    "insert into {t} select v, 0 from unnest(array['a','B','b','A','é','e','E','ä','Z','z']) v,"
    " generate_series(1, 3)",
]


def _icu_rows(dsn: str, query: str) -> list[tuple[Any, ...]]:
    """`query`'s rows over an analysed `_ICU_MIXED` table, `{t}` its name."""
    t = f"icu_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            for stmt in _ICU_MIXED:
                c.execute(stmt.format(t=t))
            c.execute(f"analyze {t}")
            return c.execute(query.format(t=t)).fetchall()
        finally:
            c.execute(f"drop table if exists {t}")


@pytest.mark.backlog_fixed("RP-1500")
def test_explain_prices_icu_comparisons_past_the_mcv_list(dsn: str) -> None:
    """With more repeating values than the MCV list holds, an equality, a
    `<>` and an `IN` list over an ICU column were unpriced: which tied
    values the list kept turned on an order not reproduced."""
    plans = [
        _explain(dsn, {"a": _ICU_MIXED}, q)
        for q in (
            "select b from {a} where t = 'x1' and b < 0",
            "select b from {a} where t <> 'x1'",
            "select b from {a} where t in ('A', 'x2')",
        )
    ]
    # 15.20.
    assert plans == [
        [
            "Bitmap Heap Scan on a  (cost=4.43..13.73 rows=1 width=4)",
            "  Recheck Cond: (t = 'x1'::text)",
            "  Filter: (b < 0)",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = 'x1'::text)",
        ],
        [
            "Seq Scan on a  (cost=0.00..34.38 rows=2010 width=4)",
            "  Filter: (t <> 'x1'::text)",
        ],
        [
            "Bitmap Heap Scan on a  (cost=8.74..18.03 rows=23 width=4)",
            "  Recheck Cond: (t = ANY ('{A,x2}'::text[]))",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..8.73 rows=23 width=0)",
            "        Index Cond: (t = ANY ('{A,x2}'::text[]))",
        ],
    ]


@pytest.mark.backlog_fixed("RP-1500")
def test_analyze_orders_an_icu_column_by_its_collation(dsn: str) -> None:
    """ANALYZE sorted an ICU column's sample by its bytes: its histogram
    read `{A,B,E,Z,a,b,e,z,ä,é}` and its correlation was byte order's."""
    [(correlation, histogram)] = _icu_rows(
        dsn,
        "select correlation, histogram_bounds::text from pg_stats"
        " where tablename = '{t}' and attname = 't'",
    )
    # 15.20.
    assert histogram == "{a,A,ä,b,B,e,E,é,z,Z}"
    assert round(correlation, 6) == 0.021934


@pytest.mark.backlog_fixed("RP-1805")
def test_analyze_records_an_icu_columns_collation(dsn: str) -> None:
    """`pg_statistic` recorded an ICU column's slots under the default
    collation (100), where PostgreSQL records the column's own."""
    rows = _icu_rows(
        dsn,
        "select c1.collname, c2.collname, c3.collname from pg_statistic s"
        " join pg_collation c1 on c1.oid = s.stacoll1"
        " join pg_collation c2 on c2.oid = s.stacoll2"
        " join pg_collation c3 on c3.oid = s.stacoll3"
        " where s.starelid = '{t}'::regclass and s.staattnum = 1",
    )
    # 15.20.
    assert rows == [("en-x-icu", "en-x-icu", "en-x-icu")]


@pytest.mark.backlog_fixed("RP-1806")
def test_explain_prices_a_range_under_an_icu_collation(dsn: str) -> None:
    """A range over an ICU column is estimated from its histogram, in the
    collation's order, and served by its index."""
    plan = _explain(dsn, {"a": _ICU_MIXED}, "select b from {a} where t < 'b'")
    # 15.20.
    assert plan == [
        "Bitmap Heap Scan on a  (cost=4.32..12.38 rows=5 width=4)",
        "  Recheck Cond: (t < 'b'::text)",
        "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.31 rows=5 width=0)",
        "        Index Cond: (t < 'b'::text)",
    ]


@pytest.mark.backlog_fixed("RP-1807")
def test_an_icu_index_does_not_serve_a_c_comparison(dsn: str) -> None:
    """An index is read only under its clause's collation
    (`IndexCollMatchesExprColl`): an ICU column's index does not serve
    `= ... collate "C"`."""
    plan = _explain(dsn, {"a": _ICU_MIXED}, "select b from {a} where t = 'x1' collate \"C\"")
    # 15.20.
    assert plan == [
        "Seq Scan on a  (cost=0.00..34.38 rows=20 width=4)",
        "  Filter: (t = 'x1'::text COLLATE \"C\")",
    ]


_INT_ARRAYS = [
    "create table {t} (t int[], b int)",
    "create index {t}_t on {t}(t)",
    "insert into {t} select array[i%100, 1], i from generate_series(1, 2000) i",
]


@pytest.mark.backlog_fixed("RP-1501")
def test_explain_array_key_with_a_filter(dsn: str) -> None:
    """An indexed array's `=` ANDed with a filter was a Bitmap Heap Scan,
    its condition the index's: `ARRAY[1, 1]` a constant, as
    `eval_const_expressions` folds it."""
    plan = _explain(dsn, {"a": _INT_ARRAYS}, "select b from {a} where t = array[1, 1] and b < 0")
    # 15.20.
    assert plan == [
        "Bitmap Heap Scan on a  (cost=4.43..22.62 rows=1 width=4)",
        "  Recheck Cond: (t = '{1,1}'::integer[])",
        "  Filter: (b < 0)",
        "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
        "        Index Cond: (t = '{1,1}'::integer[])",
    ]


@pytest.mark.backlog_fixed("RP-1502")
def test_explain_prices_a_join_of_two_collations(dsn: str) -> None:
    """The join's collation is `"C"`, which only `b`'s index shares: the
    join was declined unpriced, and its default-collation member printed
    without the relabel to the class's collation."""
    plan = _explain(dsn, {"a": _TEXT_PK, "b": _C_TEXT}, _TWO_COLLATIONS)
    # 15.20.
    assert plan == [
        "Hash Join  (cost=90.51..129.02 rows=1 width=4)",
        "  Hash Cond: ((a.a)::text = b.t)",
        "  ->  Seq Scan on a  (cost=0.00..31.00 rows=2000 width=9)",
        "  ->  Hash  (cost=90.50..90.50 rows=1 width=7)",
        "        ->  Seq Scan on b  (cost=0.00..90.50 rows=1 width=7)",
        "              Filter: (b = 5)",
    ]


@pytest.mark.backlog_fixed("RP-1502")
def test_a_join_of_two_collations_probes_the_shared_index(dsn: str) -> None:
    """A nested loop probing `b`'s `"C"` index, a join on two keys and a
    comma join each print the default-collation member relabelled to the
    class's collation (`canonicalize_ec_expression`); a LEFT join's
    clause, which makes no class, is printed as written."""
    tables = {"a": _TEXT_PK, "b": _C_TEXT}
    plans = [
        _explain(dsn, tables, q)
        for q in [
            "select {a}.b from {a} join {b} on {a}.a = {b}.t where {a}.b = 5",
            "select {a}.b from {a} join {b} on {a}.a = {b}.t and {a}.b = {b}.b",
            "select {a}.b from {a}, {b} where {a}.a = {b}.t and {b}.b = 5",
            "select {a}.b from {a} left join {b} on {a}.a = {b}.t",
        ]
    ]
    # 15.20.
    assert plans == [
        [
            "Nested Loop  (cost=0.28..44.31 rows=1 width=4)",
            "  ->  Seq Scan on a  (cost=0.00..36.00 rows=1 width=9)",
            "        Filter: (b = 5)",
            "  ->  Index Only Scan using b_t_idx on b  (cost=0.28..8.30 rows=1 width=7)",
            "        Index Cond: (t = (a.a)::text)",
        ],
        [
            "Hash Join  (cost=61.00..165.25 rows=1 width=4)",
            "  Hash Cond: ((b.t = (a.a)::text) AND (b.b = a.b))",
            "  ->  Seq Scan on b  (cost=0.00..78.00 rows=5000 width=11)",
            "  ->  Hash  (cost=31.00..31.00 rows=2000 width=9)",
            "        ->  Seq Scan on a  (cost=0.00..31.00 rows=2000 width=9)",
        ],
        [
            "Hash Join  (cost=90.51..129.02 rows=1 width=4)",
            "  Hash Cond: ((a.a)::text = b.t)",
            "  ->  Seq Scan on a  (cost=0.00..31.00 rows=2000 width=9)",
            "  ->  Hash  (cost=90.50..90.50 rows=1 width=7)",
            "        ->  Seq Scan on b  (cost=0.00..90.50 rows=1 width=7)",
            "              Filter: (b = 5)",
        ],
        [
            "Hash Right Join  (cost=56.00..147.14 rows=2000 width=4)",
            "  Hash Cond: (b.t = a.a)",
            "  ->  Seq Scan on b  (cost=0.00..78.00 rows=5000 width=7)",
            "  ->  Hash  (cost=31.00..31.00 rows=2000 width=9)",
            "        ->  Seq Scan on a  (cost=0.00..31.00 rows=2000 width=9)",
        ],
    ]


@pytest.mark.backlog("RP-1502")
def test_explain_prices_a_join_filter_on_an_indexed_string_key(dsn: str) -> None:
    """A join filter's inequality probes the index under the clause's
    collation, one collation or two; where no index shares it, it stays
    the loop's Join Filter."""
    plans = [
        _explain(dsn, {"a": _TEXT_PK, "b": b}, q)
        for b, q in [
            (_C_TEXT, "select {a}.b from {a} join {b} on {b}.t > {a}.a where {a}.b = 5"),
            (
                [line.replace(' collate "C"', "") for line in _C_TEXT],
                "select {a}.b from {a} join {b} on {b}.t > {a}.a where {a}.b = 5",
            ),
            (_C_TEXT, "select {a}.b from {b} join {a} on {a}.a > {b}.t where {b}.b = 5"),
        ]
    ]
    # 15.20.
    probe = [
        "Nested Loop  (cost=0.28..106.12 rows=1667 width=4)",
        "  ->  Seq Scan on a  (cost=0.00..36.00 rows=1 width=9)",
        "        Filter: (b = 5)",
        "  ->  Index Only Scan using b_t_idx on b  (cost=0.28..53.45 rows=1667 width=7)",
        "        Index Cond: (t > a.a)",
    ]
    assert plans == [
        probe,
        probe,
        [
            "Nested Loop  (cost=0.00..146.50 rows=667 width=4)",
            "  Join Filter: (a.a > b.t)",
            "  ->  Seq Scan on b  (cost=0.00..90.50 rows=1 width=7)",
            "        Filter: (b = 5)",
            "  ->  Seq Scan on a  (cost=0.00..31.00 rows=2000 width=9)",
        ],
    ]


@pytest.mark.backlog("RP-1819")
def test_explain_a_semi_join_of_two_collations(dsn: str) -> None:
    """An EXISTS correlated by keys of two collations: 15.20 hashes it
    priced, its default-collation member relabelled to `"C"`."""
    plan = _explain(
        dsn,
        {"a": _TEXT_PK, "b": _C_TEXT},
        "select {a}.b from {a} where exists (select from {b} where {b}.t = {a}.a)",
    )
    # 15.20.
    assert plan == [
        "Hash Semi Join  (cost=140.50..199.00 rows=2000 width=4)",
        "  Hash Cond: ((a.a)::text = b.t)",
        "  ->  Seq Scan on a  (cost=0.00..31.00 rows=2000 width=9)",
        "  ->  Hash  (cost=78.00..78.00 rows=5000 width=7)",
        "        ->  Seq Scan on b  (cost=0.00..78.00 rows=5000 width=7)",
    ]


@pytest.mark.backlog_fixed("RP-1820")
def test_explain_sort_key_names_a_non_default_collation(dsn: str) -> None:
    """A sort under a collation other than its type's default prints it
    (`show_sortorder_options`): `t COLLATE "C"`, and an expression's too."""
    tables = {"b": _C_TEXT}
    plans = [
        _explain(dsn, tables, "select * from {b} order by b, t"),
        _explain(dsn, tables, "select * from {b} where b > 3 order by t || 'x'"),
    ]
    # 15.20.
    assert plans == [
        [
            "Sort  (cost=385.19..397.69 rows=5000 width=11)",
            '  Sort Key: b, t COLLATE "C"',
            "  ->  Seq Scan on b  (cost=0.00..78.00 rows=5000 width=11)",
        ],
        [
            "Sort  (cost=409.98..422.47 rows=4997 width=43)",
            "  Sort Key: ((t || 'x'::text)) COLLATE \"C\"",
            "  ->  Seq Scan on b  (cost=0.00..102.99 rows=4997 width=43)",
            "        Filter: (b > 3)",
        ],
    ]


@pytest.mark.backlog_fixed("RP-1821")
def test_an_indeterminate_collation_carries_its_hint(dsn: str) -> None:
    """`=` over a `"C"` and an ICU column, two implicit collations neither
    of them the default, is `check_collation_set`'s 42P22, which carries
    a hint: it was sent without one."""
    names = {k: f"{k}_{uuid.uuid4().hex[:8]}" for k in ("b", "d")}
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            c.execute(f'create table {names["b"]} (t text collate "C")')
            c.execute(f'create table {names["d"]} (u text collate "en-x-icu")')
            with pytest.raises(psycopg.Error) as e:
                c.execute(f"select count(*) from {names['b']} b join {names['d']} d on b.t = d.u")
        finally:
            for name in names.values():
                c.execute(f"drop table if exists {name}")
    # 15.20.
    assert (e.value.sqlstate, str(e.value.diag.message_primary), e.value.diag.message_hint) == (
        "42P22",
        "could not determine which collation to use for string comparison",
        "Use the COLLATE clause to set the collation explicitly.",
    )


@pytest.mark.backlog_fixed("RP-1503")
def test_explain_prices_a_group_by_of_indexed_text(dsn: str) -> None:
    """A HashAggregate over an indexed text key was unpriced: an index on
    a table refused the pricing, where PostgreSQL weighs the
    GroupAggregate over the index scan in the keys' order and keeps the
    hash."""
    plan = _explain(
        dsn,
        {
            "a": [
                "create table {t} (t text, b int)",
                "create index {t}_t on {t}(t)",
                "insert into {t} select 'x'||(i%100), i from generate_series(1, 2000) i",
            ]
        },
        "select t, count(*) from {a} group by t",
    )
    # 15.20.
    assert plan == [
        "HashAggregate  (cost=39.00..40.00 rows=100 width=11)",
        "  Group Key: t",
        "  ->  Seq Scan on a  (cost=0.00..29.00 rows=2000 width=3)",
    ]


@pytest.mark.backlog_fixed("RP-1813")
def test_explain_array_constant_on_the_left(dsn: str) -> None:
    """`ARRAY[1, 1] = t` was an unpriced Seq Scan: the constant on the
    left is the column's clause through the commutator, its Recheck Cond
    as written and its Index Cond with the key on the left."""
    plan = _explain(dsn, {"a": _INT_ARRAYS}, "select b from {a} where array[1, 1] = t and b < 0")
    # 15.20.
    assert plan == [
        "Bitmap Heap Scan on a  (cost=4.43..22.62 rows=1 width=4)",
        "  Recheck Cond: ('{1,1}'::integer[] = t)",
        "  Filter: (b < 0)",
        "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
        "        Index Cond: (t = '{1,1}'::integer[])",
    ]


@pytest.mark.backlog_fixed("RP-1814")
def test_explain_orders_an_array_equality_after_a_filter(dsn: str) -> None:
    """An unindexed array's `= ARRAY[...]` joins an equivalence class, put
    back after the scan's other quals; it was printed first, as written."""
    unindexed = [_INT_ARRAYS[0], _INT_ARRAYS[2]]
    plan = _explain(dsn, {"a": unindexed}, "select b from {a} where t = array[1, 1] and b < 0")
    # 15.20.
    assert plan == [
        "Seq Scan on a  (cost=0.00..47.00 rows=1 width=4)",
        "  Filter: ((b < 0) AND (t = '{1,1}'::integer[]))",
    ]


@pytest.mark.backlog_fixed("RP-1815")
def test_explain_prices_an_aggregate_over_an_array_key(dsn: str) -> None:
    """An Aggregate over an indexed array's `=` is priced over its Bitmap
    Heap Scan, with no Subquery Scan between."""
    plan = _explain(dsn, {"a": _INT_ARRAYS}, "select count(*) from {a} where t = array[1, 1]")
    # 15.20.
    assert plan == [
        "Aggregate  (cost=22.63..22.64 rows=1 width=8)",
        "  ->  Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=0)",
        "        Recheck Cond: (t = '{1,1}'::integer[])",
        "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
        "              Index Cond: (t = '{1,1}'::integer[])",
    ]


@pytest.mark.backlog_fixed("RP-1815")
def test_explain_prices_a_sort_over_an_array_key(dsn: str) -> None:
    """A Sort over an indexed array's `=` ANDed with a filter is priced."""
    plan = _explain(
        dsn, {"a": _INT_ARRAYS}, "select b from {a} where t = array[1, 1] and b < 500 order by b"
    )
    # 15.20.
    assert plan == [
        "Sort  (cost=22.68..22.69 rows=5 width=4)",
        "  Sort Key: b",
        "  ->  Bitmap Heap Scan on a  (cost=4.43..22.62 rows=5 width=4)",
        "        Recheck Cond: (t = '{1,1}'::integer[])",
        "        Filter: (b < 500)",
        "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
        "              Index Cond: (t = '{1,1}'::integer[])",
    ]


@pytest.mark.backlog_fixed("RP-1816")
def test_explain_an_in_list_of_arrays_is_a_bitmap_or(dsn: str) -> None:
    """An `IN` list of arrays is an `OR` of `=` (there is no array of
    `integer[]` for a ScalarArrayOpExpr), each arm its own Bitmap Index
    Scan under a BitmapOr."""
    plan = _explain(
        dsn, {"a": _INT_ARRAYS}, "select b from {a} where t in (array[1, 1], array[2, 1])"
    )
    # 15.20.
    assert plan == [
        "Bitmap Heap Scan on a  (cost=8.88..26.48 rows=40 width=4)",
        "  Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]))",
        "  ->  BitmapOr  (cost=8.88..8.88 rows=40 width=0)",
        "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
        "              Index Cond: (t = '{1,1}'::integer[])",
        "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
        "              Index Cond: (t = '{2,1}'::integer[])",
    ]


@pytest.mark.backlog_fixed("RP-1817")
def test_explain_a_two_dimensional_array_key(dsn: str) -> None:
    """`ARRAY[[1, 1]]` folds to one constant, `'{{1,1}}'::integer[]`, and
    an indexed `=` against it is an Index Scan."""
    plan = _explain(dsn, {"a": _INT_ARRAYS}, "select b from {a} where t = array[[1, 1]]")
    # 15.20.
    assert plan == [
        "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
        "  Index Cond: (t = '{{1,1}}'::integer[])",
    ]


@pytest.mark.backlog_fixed("RP-1818")
def test_explain_prices_an_array_built_from_a_column(dsn: str) -> None:
    """`t = ARRAY[b, 1]` is no index qual; its Seq Scan is priced, the
    `=` estimated without a constant (`eqsel`'s non-constant branch)."""
    plan = _explain(dsn, {"a": _INT_ARRAYS}, "select b from {a} where t = array[b, 1]")
    # 15.20.
    assert plan == [
        "Seq Scan on a  (cost=0.00..42.00 rows=10 width=4)",
        "  Filter: (t = ARRAY[b, 1])",
    ]
