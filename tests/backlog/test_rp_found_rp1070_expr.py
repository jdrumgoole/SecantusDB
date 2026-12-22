"""Gap tests of divergences found while working RP-1070 (EXPLAIN of an
expression index's conditions, and the statistics ANALYZE keeps of its
expressions):

- A comparison of an indexed expression written through an alias,
  `lower(x.t) = 'x5'`, is not read through the index, and is unpriced
  (RP-1792).
- A comparison of an indexed expression the index cannot serve, `lower(t)
  like 'x1%'`, is unpriced: PostgreSQL estimates it from the expression's
  statistics (`examine_variable`, RP-1793).
- An index on `coalesce(t, '')`: its statistics' width counts a 4-byte
  header where the value is the column's own datum (RP-1794), and its
  comparisons are unpriced (RP-1795).
- An expression index's `relpages` is not its B-tree's (RP-1796).
- An index keying a column and an expression serves neither here
  (RP-1797).

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8
(2026-12-02), over analysed tables of 2,000 rows `(i, i, 'x'||i)` unless
a test says otherwise.
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _answers(dsn: str, index: str, queries: list[str], rows: int = 2000) -> list[list[tuple]]:
    """Each query's rows over a fresh `t(a int, b int, t text)` with the
    index `index` (`{t}` is the table), analysed."""
    t = f"ix_x_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (a int, b int, t text)")
        try:
            c.execute(index.format(t=t))
            c.execute(f"insert into {t} select i, i, 'x'||i from generate_series(1, {rows}) i")
            c.execute(f"analyze {t}")
            return [c.execute(q.format(t=t)).fetchall() for q in queries]
        finally:
            c.execute(f"drop table {t}")


def _plan(dsn: str, index: str, query: str) -> list[str]:
    [rows] = _answers(dsn, index, [f"explain {query}"])
    return [r[0] for r in rows]


@pytest.mark.backlog_fixed("RP-1792")
def test_a_qualified_indexed_expression_reads_its_index(dsn: str) -> None:
    """`lower(x.t) = 'x5'` over an alias is the index's condition on 15.20;
    it was a Filter on an unpriced Seq Scan, the qualified operand not
    matched with the index's `lower(t)` (RP-1792)."""
    plan = _plan(
        dsn,
        "create index {t}_l on {t}(lower(t))",
        "select * from {t} x where lower(x.t) = 'x5'",
    )
    # 15.20.
    assert plan[0].startswith("Index Scan using ix_x_")
    assert plan[0].endswith(" x  (cost=0.28..8.29 rows=1 width=13)")
    assert plan[1:] == ["  Index Cond: (lower(t) = 'x5'::text)"]


@pytest.mark.backlog_fixed("RP-1793")
def test_a_pattern_over_an_indexed_expression_reads_its_statistics(dsn: str) -> None:
    """`lower(t) like 'x1%'` is estimated from the statistics ANALYZE keeps
    of the indexed `lower(t)`: 1,111 rows on 15.20. It was an unpriced
    scan, the pattern not read as the index expression's (RP-1793)."""
    plan = _plan(
        dsn,
        "create index {t}_l on {t}(lower(t))",
        "select b from {t} where lower(t) like 'x1%'",
    )
    # 15.20, C.UTF-8.
    assert plan[0].endswith("(cost=0.00..41.00 rows=1111 width=4)"), plan


@pytest.mark.backlog_fixed("RP-1794")
def test_a_passed_through_index_expression_keeps_its_width(dsn: str) -> None:
    """`coalesce(t, '')` returns the column's own datum, whose 1-byte
    header the statistics' width counts: 5 on 15.20; it was 8, every
    value measured as computed."""
    [rows] = _answers(
        dsn,
        "create index {t}_c on {t}(coalesce(t, ''))",
        [
            "select attname, avg_width from pg_stats where tablename = "
            "(select indexrelid::regclass::text from pg_index "
            "where indrelid = '{t}'::regclass)"
        ],
    )
    # 15.20.
    assert rows == [("coalesce", 5)]


@pytest.mark.backlog_fixed("RP-1794")
@pytest.mark.parametrize(
    ("key", "width"),
    [("((t::varchar))", 5), ("(nullif(t, 'x'))", 5), ("(lower(t))", 8)],
)
def test_an_index_expression_width_follows_its_datum(dsn: str, key: str, width: int) -> None:
    """A relabelling cast and NULLIF hand the heap's datum through (1-byte
    header); `lower` makes a new value (4-byte header). 15.20."""
    [rows] = _answers(
        dsn,
        "create index {t}_w on {t}" + key,
        [
            "select avg_width from pg_stats where tablename = "
            "(select indexrelid::regclass::text from pg_index "
            "where indrelid = '{t}'::regclass)"
        ],
    )
    assert rows == [(width,)]


@pytest.mark.backlog_fixed("RP-1795")
def test_a_coalesce_index_condition_is_priced(dsn: str) -> None:
    """`coalesce(t, '') = 'x5'` over an index on it is an Index Scan at
    `cost=0.28..8.29` on 15.20; it was unpriced, COALESCE not modelled as
    an expression (RP-1432)."""
    plan = _plan(
        dsn,
        "create index {t}_c on {t}(coalesce(t, ''))",
        "select a from {t} where coalesce(t, '') = 'x5'",
    )
    # 15.20.
    assert plan[0].endswith("(cost=0.28..8.29 rows=1 width=4)"), plan
    assert plan[1:] == ["  Index Cond: (COALESCE(t, ''::text) = 'x5'::text)"]


@pytest.mark.backlog_fixed("RP-1796")
def test_an_expression_index_has_its_pages(dsn: str) -> None:
    """Over 5,000 rows inserted after the indexes were made, `pg_class`
    holds 24 pages for an index on `lower(t)` and 16 for one on `(a * 2)`
    on 15.20 (their B-trees' page splits); here both held 15, every key
    modelled as NULL."""
    [rows] = _answers(
        dsn,
        "create index {t}_l on {t}(lower(t)); create index {t}_e on {t}((a * 2))",
        [
            "select relpages from pg_class where oid in "
            "(select indexrelid from pg_index where indrelid = '{t}'::regclass) "
            "order by relname"
        ],
        rows=5000,
    )
    # 15.20: `_e` then `_l`.
    assert rows == [(16,), (24,)]


@pytest.mark.backlog_fixed("RP-1797")
def test_an_index_keying_a_column_and_an_expression_serves_both(dsn: str) -> None:
    """Over an index on `(a, lower(t))`, `a = 5` is an Index Only Scan on
    15.20 and `lower(t) = 'x50'` a Seq Scan at `cost=0.00..41.00`. They
    were a Seq Scan and an unpriced scan: the index kept all its keys in
    one hidden field, which no scan reads (RP-1797)."""
    index = "create index {t}_m on {t}(a, lower(t))"
    by_column = _plan(dsn, index, "select a from {t} where a = 5")
    by_expression = _plan(dsn, index, "select a from {t} where lower(t) = 'x50'")
    # 15.20.
    assert by_column[0].startswith("Index Only Scan using ")
    assert by_column[0].endswith("(cost=0.28..8.29 rows=1 width=4)")
    assert by_column[1:] == ["  Index Cond: (a = 5)"]
    assert by_expression[0].endswith("(cost=0.00..41.00 rows=1 width=4)"), by_expression


@pytest.mark.backlog_fixed("RP-1797")
def test_an_index_keying_a_column_and_an_expression_keeps_every_row(dsn: str) -> None:
    """An index keyed on a column and an expression is stored key by key,
    each row in it as a B-tree holds it, NULL keys too (RP-1797). Measured
    on 15.20 (2026-12-22): a UNIQUE one keeps NULLs distinct, names its
    key in a 23505, arbitrates ON CONFLICT, and moves with a rename; a
    dropped one enforces nothing; a UNIQUE constraint over a `char(n)`
    compares it as `bpchar`; a `NULLS NOT DISTINCT` build shows its NULL
    as `null`; and a row whose expression is NULL is found by the
    index's column."""
    t = f"ix_u_{uuid.uuid4().hex[:8]}"
    v = f"ix_v_{uuid.uuid4().hex[:8]}"

    def error(c: psycopg.Connection, sql: str) -> tuple[str | None, str | None]:
        with pytest.raises(psycopg.Error) as e:
            c.execute(sql)
        return e.value.sqlstate, e.value.diag.message_detail

    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (a int, t text, c char(3))")
        c.execute(f"create table {v} (a int, c char(4), unique (a, c))")
        try:
            c.execute(f"create unique index {t}_m on {t} (a, lower(t))")
            c.execute(f"insert into {t} values (1, 'X', 'p')")
            assert error(c, f"insert into {t} values (1, 'x', 'q')") == (
                "23505",
                "Key (a, lower(t))=(1, x) already exists.",
            )
            c.execute(f"insert into {t} values (1, null, 'r')")
            c.execute(f"insert into {t} values (1, null, 's')")
            c.execute(
                f"insert into {t} values (2, 'x', 't') "
                "on conflict (a, lower(t)) do update set c = 'zz'"
            )
            c.execute(
                f"insert into {t} values (1, 'X', 'u') "
                "on conflict (a, lower(t)) do update set c = 'up'"
            )
            rows = c.execute(f"select a, t, c from {t} order by a, c").fetchall()
            assert rows == [(1, None, "r  "), (1, None, "s  "), (1, "X", "up "), (2, "x", "t  ")]
            # The rows whose expression is NULL are in the index.
            assert c.execute(f"select count(*) from {t} where a = 1").fetchone() == (3,)
            c.execute(f"alter index {t}_m rename to {t}_n")
            assert error(c, f"insert into {t} values (1, 'x', 'v')") == (
                "23505",
                "Key (a, lower(t))=(1, x) already exists.",
            )
            assert error(
                c, f"create unique index {t}_nn on {t} (a, upper(t)) nulls not distinct"
            ) == ("23505", "Key (a, upper(t))=(1, null) is duplicated.")
            c.execute(f"drop index {t}_n")
            c.execute(f"insert into {t} values (1, 'x', 'w')")
            assert c.execute(f"select count(*) from {t} where a = 1").fetchone() == (4,)
            c.execute(f"insert into {v} values (1, 'ab')")
            assert error(c, f"insert into {v} values (1, 'ab  ')") == (
                "23505",
                "Key (a, c)=(1, ab  ) already exists.",
            )
            c.execute(f"insert into {v} values (1, null)")
            c.execute(f"insert into {v} values (1, null)")
            assert c.execute(f"select count(*) from {v}").fetchone() == (3,)
        finally:
            c.execute(f"drop table {t}")
            c.execute(f"drop table {v}")


@pytest.mark.backlog_fixed("RP-1797")
def test_an_ordered_expression_index_serves_its_order(dsn: str) -> None:
    """Found working RP-1797, measured on 15.20 (2026-12-22): an ORDER BY
    key the WHERE sets equal to a constant is redundant, a computed one
    too (`pathkey_is_redundant`); a Sort by keys both ways over a computed
    key is priced; and an index on `(lower(t), a desc)` gives `a`'s order
    past `lower(t) = 't3'`, forwards for `a desc` and backwards for `a`.
    They were a Sort by the fixed key, unpriced plans, and a Sort."""
    t = f"ix_o_{uuid.uuid4().hex[:8]}"
    u = f"ix_p_{uuid.uuid4().hex[:8]}"

    def plan(c: psycopg.Connection, q: str) -> list[str]:
        return [r[0] for r in c.execute(f"explain {q}").fetchall()]

    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (a int, t text)")
        c.execute(f"create table {u} (a int, t text)")
        try:
            c.execute(f"insert into {t} select i % 7, 'T'||(i%5) from generate_series(1,50) i")
            c.execute(f"analyze {t}")
            fixed = f"select a from {t} where lower(t) = 't3' order by lower(t)"
            assert plan(c, f"{fixed}, a desc") == [
                "Sort  (cost=1.76..1.77 rows=1 width=36)",
                "  Sort Key: a DESC",
                f"  ->  Seq Scan on {t}  (cost=0.00..1.75 rows=1 width=36)",
                "        Filter: (lower(t) = 't3'::text)",
            ]
            assert plan(c, fixed) == [
                f"Seq Scan on {t}  (cost=0.00..1.75 rows=1 width=36)",
                "  Filter: (lower(t) = 't3'::text)",
            ]
            both_ways = [
                "Sort  (cost=3.04..3.16 rows=50 width=36)",
                "  Sort Key: (lower(t)), a DESC",
                f"  ->  Seq Scan on {t}  (cost=0.00..1.62 rows=50 width=36)",
            ]
            assert plan(c, f"select a from {t} order by lower(t), a desc") == both_ways
            c.execute(f"create index {t}_m on {t} (lower(t), a desc)")
            c.execute(f"analyze {t}")
            assert plan(c, f"{fixed}, a desc") == [
                "Sort  (cost=1.94..1.97 rows=10 width=36)",
                "  Sort Key: a DESC",
                f"  ->  Seq Scan on {t}  (cost=0.00..1.77 rows=10 width=36)",
                "        Filter: (lower(t) = 't3'::text)",
            ]
            assert plan(c, f"select a from {t} order by lower(t), a desc") == both_ways
            c.execute(f"create index {u}_m on {u} (lower(t), a desc)")
            c.execute(f"insert into {u} select i % 50, 'T'||(i%40) from generate_series(1,6000) i")
            c.execute(f"analyze {u}")
            for order, scan in (("a desc", "Index Scan"), ("a", "Index Scan Backward")):
                q = f"select a from {u} where lower(t) = 't3' order by {order} limit 2"
                assert plan(c, q) == [
                    "Limit  (cost=0.28..1.81 rows=2 width=4)",
                    f"  ->  {scan} using {u}_m on {u}  (cost=0.28..114.87 rows=150 width=4)",
                    "        Index Cond: (lower(t) = 't3'::text)",
                ]
            q = f"select a from {u} where lower(t) = 't3' order by a desc limit 2"
            assert c.execute(q).fetchall() == [(43,), (43,)]
        finally:
            c.execute(f"drop table {t}")
            c.execute(f"drop table {u}")
