"""A select-list entry or sort key is charged its coercions and casts
(RP-1933).

`cost_qual_eval` charges an expression its operators, the coercions those
operators add to their operands (`make_fn_arguments`: `a || 'x'` is the
inlined `anytextcat`, `(a)::text || 'x'::text`, an `int4out` and a `textin`
beside `textcat`; `a + 1.5` adds `numeric(int4)`), and its casts: a cast
function's `procost`, a CoerceViaIO's output and input functions, nothing
for a binary-coercible RelabelType, and a type modifier's length-coercion
function (`coerce_type_typmod`). A cast that comes back to the column's own
type through RelabelTypes alone is the column (`applyRelabelType`), its
width its statistics'. A type modifier's width is `get_typavgwidth`'s
(`varchar(3)` and `numeric(10,2)` are 16). A sort key that is a select-list
entry is that entry, already computed.

Every plan was measured on a private, freshly initdb'd PostgreSQL 15.20
cluster (`--locale=C.UTF-8`) with `_SETUP`'s table (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1933_select_list_costs"

_SETUP = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "analyze e",
]


@pytest.fixture(scope="module")
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    dsn = _dsn(rust_pg)
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")
        admin.execute(f"create database {_DB}")
    with psycopg.connect(f"{dsn} dbname={_DB}", autocommit=True) as c:
        for s in _SETUP:
            c.execute(s)
        yield c


PLANS = [
    ("select a || 'x' from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=32)"]),
    ("select a + 1.5 from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)"]),
    ("select a::text || 'x' from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=32)"]),
    (
        "select b || 'x' from e order by a || 'x'",
        [
            "Sort  (cost=74.83..77.33 rows=1000 width=64)",
            "  Sort Key: (((a)::text || 'x'::text))",
            "  ->  Seq Scan on e  (cost=0.00..25.00 rows=1000 width=64)",
        ],
    ),
    ("select b || 'x' from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=32)"]),
    ("select a + 1 from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=4)"]),
    ("select a::text from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)"]),
    ("select a::bigint + 1 from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=8)"]),
    ("select a + 1::bigint from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=8)"]),
    ("select a * 2.0 from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)"]),
    ("select (a + 1)::text from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=32)"]),
    ("select b || a from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=32)"]),
    ("select a || b from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=32)"]),
    ("select b::varchar || 'x' from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=32)"]),
    ("select a::numeric + 1 from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)"]),
    ("select a::float8 / 2 from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=8)"]),
    ("select length(b) from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=4)"]),
    ("select length(a::text) from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=4)"]),
    ("select abs(a) + 1.5 from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=32)"]),
    ("select upper(b) || a from e", ["Seq Scan on e  (cost=0.00..25.00 rows=1000 width=32)"]),
    (
        "select a + 1.5 from e order by a + 1.5",
        [
            "Sort  (cost=69.83..72.33 rows=1000 width=32)",
            "  Sort Key: (((a)::numeric + 1.5))",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)",
        ],
    ),
    (
        "select * from e order by a || 'x'",
        [
            "Sort  (cost=72.33..74.83 rows=1000 width=39)",
            "  Sort Key: (((a)::text || 'x'::text))",
            "  ->  Seq Scan on e  (cost=0.00..22.50 rows=1000 width=39)",
        ],
    ),
    (
        "select * from e order by a::text",
        [
            "Sort  (cost=69.83..72.33 rows=1000 width=39)",
            "  Sort Key: ((a)::text)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1000 width=39)",
        ],
    ),
    (
        "select * from e order by a + 1.5",
        [
            "Sort  (cost=69.83..72.33 rows=1000 width=39)",
            "  Sort Key: (((a)::numeric + 1.5))",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1000 width=39)",
        ],
    ),
    ("select a::int8 from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=8)"]),
    ("select a::text::int4 from e", ["Seq Scan on e  (cost=0.00..25.00 rows=1000 width=4)"]),
    ("select b::int4 + 1 from e", ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=4)"]),
    (
        "select a || 'x', b || a, a + 1.5 from e",
        ["Seq Scan on e  (cost=0.00..35.00 rows=1000 width=96)"],
    ),
    ("select a::int4 from e", ["Seq Scan on e  (cost=0.00..15.00 rows=1000 width=4)"]),
    ("select b::varchar from e", ["Seq Scan on e  (cost=0.00..15.00 rows=1000 width=32)"]),
    ("select b::text from e", ["Seq Scan on e  (cost=0.00..15.00 rows=1000 width=3)"]),
    ("select a::float8 from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=8)"]),
    ("select a::numeric from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=32)"]),
    ("select a::bool from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=1)"]),
    ("select a::text::varchar from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)"]),
    ("select b::varchar(3) from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=16)"]),
    ("select a::numeric(10,2) from e", ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=16)"]),
    ("select b::name from e", ["Seq Scan on e  (cost=0.00..17.50 rows=1000 width=64)"]),
    (
        "select a::text, b::varchar, a::int8 from e",
        ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=72)"],
    ),
    (
        "select a::text from e order by a::text",
        [
            "Sort  (cost=69.83..72.33 rows=1000 width=32)",
            "  Sort Key: ((a)::text)",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)",
        ],
    ),
    (
        "select count(*) from e group by a::text",
        [
            "HashAggregate  (cost=25.00..40.00 rows=1000 width=40)",
            "  Group Key: (a)::text",
            "  ->  Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)",
        ],
    ),
    (
        "select * from e e1 join e e2 on e1.b::varchar = e2.b",
        [
            "Hash Join  (cost=27.50..1170.00 rows=100000 width=14)",
            "  Hash Cond: (e1.b = e2.b)",
            "  ->  Seq Scan on e e1  (cost=0.00..15.00 rows=1000 width=7)",
            "  ->  Hash  (cost=15.00..15.00 rows=1000 width=7)",
            "        ->  Seq Scan on e e2  (cost=0.00..15.00 rows=1000 width=7)",
        ],
    ),
    (
        "select b::varchar(3) || 'x' from e",
        ["Seq Scan on e  (cost=0.00..20.00 rows=1000 width=32)"],
    ),
    (
        "select (a + 1.5)::numeric(10,2) from e",
        ["Seq Scan on e  (cost=0.00..22.50 rows=1000 width=16)"],
    ),
]


@pytest.mark.backlog_fixed("RP-1933")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_select_list_entry_is_charged_its_casts(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected
