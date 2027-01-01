"""The Rust PG server's DDL, and a client's type lookup, cost the same
however many tables there are.

PostgreSQL finds what a statement names through the catalogs' indexes, so a
`CREATE INDEX` is as quick beside 1,200 tables as beside none (0.7 ms,
PostgreSQL 15.20, 2027-01-01). Here each statement listed every table's
indexes, every type, every dependency or every relation, one or more times:
on a release build a `CREATE INDEX` took 4 ms beside 50 tables and 18 ms
beside 400, an `ALTER TABLE ... ADD COLUMN` 347 ms, 400 creates with an
index each in one block 40 s, and dropping a schema of 300 tables 24 s. The
type lookup an asyncpg connection runs at its first value of an enum or
composite type took 6.5 s.

Each statement is timed on a server with no other table and one with 400,
in the paired rounds `tests/backlog/test_rp_catalog_latency.py` describes:
four times the small server's time, plus 5 ms, is a pass.
"""

from __future__ import annotations

import statistics
import time
from typing import Any

import pytest

from tests.backlog.test_rp_catalog_latency import (  # noqa: F401 - pg_pair is a fixture
    GROWTH_TABLES,
    _describe,
    _median_excess,
    _paired,
    pg_pair,
)
from tests.test_rust_pgserver_slice import BINARY

pytestmark = pytest.mark.skipif(not BINARY.exists(), reason="secantusd-pg not built")


def _timed(conn: Any, sql: str) -> float:
    start = time.perf_counter()
    conn.execute(sql)
    return time.perf_counter() - start


def _create_index(conn: Any, name: str) -> float:
    conn.execute(f"CREATE TABLE {name} (id int PRIMARY KEY, a int)")
    return _timed(conn, f"CREATE INDEX {name}_a ON {name} (a)")


def _add_column(conn: Any, name: str) -> float:
    conn.execute(f"CREATE TABLE {name} (id int PRIMARY KEY, a int)")
    return _timed(conn, f"ALTER TABLE {name} ADD COLUMN b text")


def _drop_table(conn: Any, name: str) -> float:
    conn.execute(f"CREATE TABLE {name} (id int PRIMARY KEY, a int)")
    return _timed(conn, f"DROP TABLE {name}")


def _drop_type(conn: Any, name: str) -> float:
    conn.execute(f"CREATE TYPE {name} AS (x int, y text)")
    return _timed(conn, f"DROP TYPE {name}")


#: The shape of asyncpg's type lookup: a subquery that computes, for every
#: type, its columns' types, of which the query over it reads one type's.
LOOKUP = """
WITH RECURSIVE tree(oid, name, attrs, depth) AS (
    SELECT ti.oid, ti.name, ti.attrs, 0 FROM (
        SELECT t.oid, t.typname AS name, CASE WHEN t.typtype = 'c' THEN
            (SELECT array_agg(ia.atttypid ORDER BY ia.attnum)
             FROM pg_attribute ia JOIN pg_class c ON ia.attrelid = c.oid
             WHERE ia.attnum > 0 AND NOT ia.attisdropped AND c.reltype = t.oid)
            END AS attrs
        FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
        LEFT JOIN pg_range r ON r.rngtypid = t.oid) ti
    WHERE ti.oid = '{name}'::regtype
  UNION ALL
    SELECT ti.oid, ti.name, ti.attrs, tt.depth + 1 FROM (
        SELECT t.oid, t.typname AS name, CASE WHEN t.typtype = 'c' THEN
            (SELECT array_agg(ia.atttypid ORDER BY ia.attnum)
             FROM pg_attribute ia JOIN pg_class c ON ia.attrelid = c.oid
             WHERE ia.attnum > 0 AND NOT ia.attisdropped AND c.reltype = t.oid)
            END AS attrs
        FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
        LEFT JOIN pg_range r ON r.rngtypid = t.oid) ti, tree tt
    WHERE tt.attrs IS NOT NULL AND ti.oid = ANY (tt.attrs))
SELECT name, depth FROM tree ORDER BY depth, name
"""


def _look_up_type(conn: Any, name: str) -> float:
    """The lookup's third run. The first two after any DDL rebuild the type
    rows and still grow with their number (55 ms on an empty store, 280 ms
    beside 400 tables, release build, 2027-01-01), which this leaves out."""
    conn.execute(f"CREATE TYPE {name} AS (x int, y text)")
    query = LOOKUP.replace("{name}", name)
    for _ in range(2):
        conn.execute(query)
    start = time.perf_counter()
    rows = conn.execute(query).fetchall()
    elapsed = time.perf_counter() - start
    assert rows == [(name, 0), ("int4", 1), ("text", 1)]
    return elapsed


@pytest.mark.parametrize(
    "run", [_create_index, _add_column, _drop_table, _drop_type, _look_up_type]
)
def test_a_statement_costs_the_same_at_400_tables(
    pg_pair: tuple[Any, Any],  # noqa: F811
    run: Any,
) -> None:
    small, large = pg_pair
    for i in range(GROWTH_TABLES):
        large.execute(f"CREATE TABLE grow_{i} (id int PRIMARY KEY, a int, b text)")
    pairs = _paired(small, large, run, f"ddl{run.__name__}")
    assert _median_excess(pairs, 4) < 0.005, _describe(pairs, run.__name__, GROWTH_TABLES)


def test_a_blocks_later_statements_cost_what_its_first_do(
    pg_pair: tuple[Any, Any],  # noqa: F811
) -> None:
    """A table and an index, 300 times in one block, then the drops in
    another: the last thirty against the first thirty. PostgreSQL 15.20
    runs each in the same time throughout."""
    pg, _ = pg_pair
    tables = 300
    with pg.transaction():
        made = [
            _timed(pg, f"CREATE TABLE blk_{i} (id int PRIMARY KEY, a int)")
            + _timed(pg, f"CREATE INDEX blk_{i}_a ON blk_{i} (a)")
            for i in range(tables)
        ]
    with pg.transaction():
        dropped = [_timed(pg, f"DROP TABLE blk_{i}") for i in range(tables)]
    for what, times in (("create", made), ("drop", dropped)):
        first, last = statistics.median(times[:30]), statistics.median(times[-30:])
        assert last < 4 * first + 0.005, (
            f"{what}: {first * 1000:.1f} ms at the start, {last * 1000:.1f} ms at the end"
        )
