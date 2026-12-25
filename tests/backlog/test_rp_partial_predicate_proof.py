"""A clause a partial index's predicate implies through its operator
(RP-1949).

`check_index_predicates` keeps a partial index as a path where the WHERE
implies its predicate (`predOK`), and drops from `indrestrictinfo` every
clause the predicate implies. `predicate_implied_by` proves a conjunct
from a clause on its column through the B-tree implication table
(`operator_predicate_proof`, `BT_implic_table`): `a > 600` implies
`a > 500`, `b = 'v1'` implies `b <> 'v2'`, `a in (600, 700)` implies
`a > 500` (a `ScalarArrayOpExpr` of at most `MAX_SAOP_ARRAY_SIZE`
elements is the OR, or AND, of its comparisons), the constants compared
under the column's operator family: integers, `float8` and `numeric` by
value, text under the column's collation. A strict clause implies an
`IS NOT NULL` of its column. A predicate on columns the WHERE does not
name is no path, whatever it says.

Every plan was measured on a private, freshly initdb'd PostgreSQL 15.20
cluster (`--locale=C.UTF-8`) with `_SETUP`'s tables (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1949_partial_predicate_proof"

_SETUP = [
    "create table p (a int, b text)",
    "insert into p select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create index p_part on p (a) where b = 'v1'",
    "create table r (a int, b text)",
    "insert into r select g, 'v' || (g % 10) from generate_series(1, 1000) g",
    "create index r_pos on r (a) where a > 500",
    "create index r_b on r (b) where a < 100",
    'create table f (a float8, n numeric, t text collate "en-x-icu")',
    "insert into f select g, g, 'w' || g from generate_series(1, 1000) g",
    "create index f_a on f (a) where a > 500",
    "create index f_n on f (n) where n > 500",
    "create index f_t on f (a) where t > 'w5'",
    "create table e2 (a int, b text)",
    "insert into e2 select g, 'v' from generate_series(1, 1000) g",
    "create index e2_a on e2 (a)",
    "analyze p",
    "analyze r",
    "analyze f",
    "analyze e2",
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
    (
        "select * from p where b = 'v1' and b <> 'v2'",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=90 width=7)"],
    ),
    (
        "select * from p where b = 'v1' and b <> 'v1'",
        [
            "Index Scan using p_part on p  (cost=0.14..13.89 rows=90 width=7)",
            "  Filter: (b <> 'v1'::text)",
        ],
    ),
    (
        "select * from p where b <> 'v2' and b = 'v1'",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=90 width=7)"],
    ),
    (
        "select * from p where b = 'v1' and b <> 'v2' and a < 50",
        [
            "Index Scan using p_part on p  (cost=0.14..8.23 rows=4 width=7)",
            "  Index Cond: (a < 50)",
        ],
    ),
    (
        "select * from p where b = 'v1' and b <> 'v2' and b <> 'v3'",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=81 width=7)"],
    ),
    (
        "select * from p where b = 'v1' and b > 'v0'",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=90 width=7)"],
    ),
    (
        "select a from p where b = 'v1' and b <> 'v2'",
        ["Index Only Scan using p_part on p  (cost=0.14..13.64 rows=90 width=4)"],
    ),
    (
        "select * from p where b = 'v1' and b <> 'v2' order by a",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=90 width=7)"],
    ),
    (
        "select * from r where a > 600",
        ["Seq Scan on r  (cost=0.00..17.50 rows=400 width=7)", "  Filter: (a > 600)"],
    ),
    (
        "select * from r where a > 500",
        ["Seq Scan on r  (cost=0.00..17.50 rows=500 width=7)", "  Filter: (a > 500)"],
    ),
    (
        "select * from r where a >= 501",
        ["Seq Scan on r  (cost=0.00..17.50 rows=500 width=7)", "  Filter: (a >= 501)"],
    ),
    (
        "select * from r where a > 600 and a < 700",
        [
            "Index Scan using r_pos on r  (cost=0.27..10.25 rows=99 width=7)",
            "  Index Cond: ((a > 600) AND (a < 700))",
        ],
    ),
    (
        "select * from r where a = 800",
        [
            "Index Scan using r_pos on r  (cost=0.27..8.29 rows=1 width=7)",
            "  Index Cond: (a = 800)",
        ],
    ),
    (
        "select * from r where a > 400",
        ["Seq Scan on r  (cost=0.00..17.50 rows=600 width=7)", "  Filter: (a > 400)"],
    ),
    (
        "select * from r where a < 50",
        [
            "Bitmap Heap Scan on r  (cost=8.65..14.89 rows=49 width=7)",
            "  Recheck Cond: (a < 100)",
            "  Filter: (a < 50)",
            "  ->  Bitmap Index Scan on r_b  (cost=0.00..8.64 rows=99 width=0)",
        ],
    ),
    (
        "select * from r where a < 50 and b = 'v3'",
        [
            "Bitmap Heap Scan on r  (cost=4.22..9.37 rows=5 width=7)",
            "  Recheck Cond: ((b = 'v3'::text) AND (a < 100))",
            "  Filter: (a < 50)",
            "  ->  Bitmap Index Scan on r_b  (cost=0.00..4.22 rows=10 width=0)",
            "        Index Cond: (b = 'v3'::text)",
        ],
    ),
    (
        "select * from r where a <= 99 and b = 'v3'",
        [
            "Bitmap Heap Scan on r  (cost=4.22..9.37 rows=10 width=7)",
            "  Recheck Cond: ((b = 'v3'::text) AND (a < 100))",
            "  Filter: (a <= 99)",
            "  ->  Bitmap Index Scan on r_b  (cost=0.00..4.22 rows=10 width=0)",
            "        Index Cond: (b = 'v3'::text)",
        ],
    ),
    (
        "select * from r where a = 7 and b = 'v7'",
        [
            "Bitmap Heap Scan on r  (cost=4.22..9.37 rows=1 width=7)",
            "  Recheck Cond: ((b = 'v7'::text) AND (a < 100))",
            "  Filter: (a = 7)",
            "  ->  Bitmap Index Scan on r_b  (cost=0.00..4.22 rows=10 width=0)",
            "        Index Cond: (b = 'v7'::text)",
        ],
    ),
    (
        "select * from r where a > 600 and a <> 550",
        [
            "Seq Scan on r  (cost=0.00..20.00 rows=400 width=7)",
            "  Filter: ((a > 600) AND (a <> 550))",
        ],
    ),
    (
        "select * from r where 600 < a",
        ["Seq Scan on r  (cost=0.00..17.50 rows=400 width=7)", "  Filter: (600 < a)"],
    ),
    (
        "select count(*) from r where a > 900",
        [
            "Aggregate  (cost=10.27..10.28 rows=1 width=8)",
            "  ->  Index Only Scan using r_pos on r  (cost=0.27..10.02 rows=100 width=0)",
            "        Index Cond: (a > 900)",
        ],
    ),
    (
        "select * from p where b = 'v1' and b is not null",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=100 width=7)"],
    ),
    (
        "select * from p where b = 'v1' and b <> 'v2' and b is not null",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=90 width=7)"],
    ),
    (
        "select * from p where b in ('v1') and b <> 'v2'",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=90 width=7)"],
    ),
    (
        "select * from p where b = 'v1' and b <> all ('{v2,v3}')",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=80 width=7)"],
    ),
    (
        "select * from p where b = 'v1' and b not in ('v2', 'v3')",
        ["Index Scan using p_part on p  (cost=0.14..13.64 rows=80 width=7)"],
    ),
    (
        "select * from r where a in (600, 700)",
        [
            "Index Scan using r_pos on r  (cost=0.27..12.58 rows=2 width=7)",
            "  Index Cond: (a = ANY ('{600,700}'::integer[]))",
        ],
    ),
    (
        "select * from r where a > 500 and a < 700",
        [
            "Index Scan using r_pos on r  (cost=0.27..15.76 rows=199 width=7)",
            "  Index Cond: (a < 700)",
        ],
    ),
    (
        "select * from r where a between 600 and 700",
        [
            "Index Scan using r_pos on r  (cost=0.27..10.29 rows=101 width=7)",
            "  Index Cond: ((a >= 600) AND (a <= 700))",
        ],
    ),
    (
        "select * from r where a > 600 and b = 'v3'",
        [
            "Seq Scan on r  (cost=0.00..20.00 rows=40 width=7)",
            "  Filter: ((a > 600) AND (b = 'v3'::text))",
        ],
    ),
    (
        "select * from r where a < 50 and a <> 60",
        [
            "Bitmap Heap Scan on r  (cost=8.65..15.13 rows=49 width=7)",
            "  Recheck Cond: (a < 100)",
            "  Filter: ((a < 50) AND (a <> 60))",
            "  ->  Bitmap Index Scan on r_b  (cost=0.00..8.64 rows=99 width=0)",
        ],
    ),
    (
        "select * from r where a < 50 and a is not null",
        [
            "Bitmap Heap Scan on r  (cost=8.65..14.89 rows=49 width=7)",
            "  Recheck Cond: (a < 100)",
            "  Filter: (a < 50)",
            "  ->  Bitmap Index Scan on r_b  (cost=0.00..8.64 rows=99 width=0)",
        ],
    ),
    (
        "select * from f where a > 600",
        [
            "Seq Scan on f  (cost=0.00..19.50 rows=400 width=17)",
            "  Filter: (a > '600'::double precision)",
        ],
    ),
    (
        "select * from f where a > 900",
        [
            "Index Scan using f_a on f  (cost=0.27..10.02 rows=100 width=17)",
            "  Index Cond: (a > '900'::double precision)",
        ],
    ),
    (
        "select * from f where n > 900",
        [
            "Index Scan using f_n on f  (cost=0.27..10.02 rows=100 width=17)",
            "  Index Cond: (n > '900'::numeric)",
        ],
    ),
    (
        "select * from f where t = 'w99'",
        ["Seq Scan on f  (cost=0.00..19.50 rows=1 width=17)", "  Filter: (t = 'w99'::text)"],
    ),
    (
        "select * from r where a = 900 and a <> 500",
        [
            "Index Scan using r_pos on r  (cost=0.27..8.29 rows=1 width=7)",
            "  Index Cond: (a = 900)",
        ],
    ),
    (
        "select * from f where a > 900 and a <> 950",
        [
            "Index Scan using f_a on f  (cost=0.27..10.27 rows=100 width=17)",
            "  Index Cond: (a > '900'::double precision)",
            "  Filter: (a <> '950'::double precision)",
        ],
    ),
    (
        "select * from f where n > 900 and n < 950",
        [
            "Index Scan using f_n on f  (cost=0.27..9.25 rows=49 width=17)",
            "  Index Cond: ((n > '900'::numeric) AND (n < '950'::numeric))",
        ],
    ),
    (
        "select * from f where a < 900 and a > 600",
        [
            "Seq Scan on f  (cost=0.00..22.00 rows=299 width=17)",
            "  Filter: ((a < '900'::double precision) AND (a > '600'::double precision))",
        ],
    ),
    (
        "select * from e2 where a > 900.5",
        ["Seq Scan on e2  (cost=0.00..20.00 rows=333 width=6)", "  Filter: ((a)::numeric > 900.5)"],
    ),
]


@pytest.mark.backlog_fixed("RP-1949")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_partial_index_predicate_is_proved_by_its_operator(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected
