"""A column under a nondeterministic collation is estimated, and its hash
and B-tree indexes serve it (RP-1838).

CREATE INDEX over a column under a nondeterministic collation stores the
column's sort key (`__coll_key`), which the storage index compares; its
plan was a Seq Scan priced at nothing. PostgreSQL's index is the column's,
compared under the collation, its hash `hash_any` of ICU's sort key
(`hashtext`). Now:

- the port lists such an index as the column's, and the hash index's shape
  hashes the column's value under the collation;
- EXPLAIN estimates the column's comparisons with constants, equality and
  IN lists included, under the collation (no byte tie-break);
- ANALYZE sorts the sample under the collation and counts the values it
  calls equal as one (`compute_scalar_stats` over `varstr_cmp`), so the
  statistics are PostgreSQL's on mixed-case data.

Every plan and row was measured on a private, freshly initdb'd PostgreSQL
15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s tables (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1838_nondeterministic"

_SETUP = [
    "create collation ci1436 (provider = icu, locale = 'und-u-ks-level2', deterministic = false)",
    "create table h1436 (t text collate ci1436, b int) with (autovacuum_enabled = off)",
    "create index h1436_t on h1436 using hash (t)",
    "insert into h1436 select 'v' || g, g from generate_series(1, 2000) g",
    "insert into h1436 values ('a', 0)",
    "create table m1436 (t text collate ci1436, b int) with (autovacuum_enabled = off)",
    "create index m1436_t on m1436 (t)",
    "insert into m1436 select case when g % 3 = 0 then lower(chr(65 + g%26))"
    " else chr(65 + g%26) end || (g%7), g from generate_series(1, 3000) g",
    "insert into m1436 select 'z' || g, g from generate_series(1, 500) g",
    "analyze h1436",
    "analyze m1436",
]

PLANS = [
    (
        "select t from h1436 where t = 'A'",
        [
            "Index Scan using h1436_t on h1436  (cost=0.00..8.02 rows=1 width=5)",
            "  Index Cond: (t = 'A'::text)",
        ],
    ),
    (
        "select t from h1436 where t = 'V5'",
        [
            "Index Scan using h1436_t on h1436  (cost=0.00..8.02 rows=1 width=5)",
            "  Index Cond: (t = 'V5'::text)",
        ],
    ),
    (
        "select t from h1436 where t <> 'A'",
        ["Seq Scan on h1436  (cost=0.00..36.01 rows=2000 width=5)", "  Filter: (t <> 'A'::text)"],
    ),
    (
        "select t from h1436 where t in ('A', 'v7')",
        [
            "Bitmap Heap Scan on h1436  (cost=8.02..13.48 rows=2 width=5)",
            "  Recheck Cond: (t = ANY ('{A,v7}'::text[]))",
            "  ->  Bitmap Index Scan on h1436_t  (cost=0.00..8.02 rows=2 width=0)",
            "        Index Cond: (t = ANY ('{A,v7}'::text[]))",
        ],
    ),
    (
        "select b from m1436 where t = 'a1'",
        [
            "Bitmap Heap Scan on m1436  (cost=4.41..21.45 rows=17 width=4)",
            "  Recheck Cond: (t = 'a1'::text)",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..4.41 rows=17 width=0)",
            "        Index Cond: (t = 'a1'::text)",
        ],
    ),
    (
        "select b from m1436 where t = 'A1'",
        [
            "Bitmap Heap Scan on m1436  (cost=4.41..21.45 rows=17 width=4)",
            "  Recheck Cond: (t = 'A1'::text)",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..4.41 rows=17 width=0)",
            "        Index Cond: (t = 'A1'::text)",
        ],
    ),
    (
        "select b from m1436 where t < 'c'",
        [
            "Bitmap Heap Scan on m1436  (cost=6.19..25.26 rows=246 width=4)",
            "  Recheck Cond: (t < 'c'::text)",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..6.12 rows=246 width=0)",
            "        Index Cond: (t < 'c'::text)",
        ],
    ),
    (
        "select b from m1436 where t > 'Z4'",
        [
            "Bitmap Heap Scan on m1436  (cost=5.95..24.63 rows=215 width=4)",
            "  Recheck Cond: (t > 'Z4'::text)",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..5.89 rows=215 width=0)",
            "        Index Cond: (t > 'Z4'::text)",
        ],
    ),
    (
        "select b from m1436 where t = 'z77'",
        [
            "Bitmap Heap Scan on m1436  (cost=4.30..12.44 rows=3 width=4)",
            "  Recheck Cond: (t = 'z77'::text)",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..4.30 rows=3 width=0)",
            "        Index Cond: (t = 'z77'::text)",
        ],
    ),
    (
        "select b from m1436 where t between 'B' and 'd'",
        [
            "Bitmap Heap Scan on m1436  (cost=6.63..26.06 rows=229 width=4)",
            "  Recheck Cond: ((t >= 'B'::text) AND (t <= 'd'::text))",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..6.57 rows=229 width=0)",
            "        Index Cond: ((t >= 'B'::text) AND (t <= 'd'::text))",
        ],
    ),
    (
        "select b from m1436 where t = 'A1' and b > 3",
        [
            "Bitmap Heap Scan on m1436  (cost=4.41..21.49 rows=17 width=4)",
            "  Recheck Cond: (t = 'A1'::text)",
            "  Filter: (b > 3)",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..4.41 rows=17 width=0)",
            "        Index Cond: (t = 'A1'::text)",
        ],
    ),
    (
        "select b from m1436 where t in ('a1', 'B2', 'zz')",
        [
            "Bitmap Heap Scan on m1436  (cost=13.12..29.63 rows=37 width=4)",
            "  Recheck Cond: (t = ANY ('{a1,B2,zz}'::text[]))",
            "  ->  Bitmap Index Scan on m1436_t  (cost=0.00..13.11 rows=37 width=0)",
            "        Index Cond: (t = ANY ('{a1,B2,zz}'::text[]))",
        ],
    ),
    (
        "select b from m1436 where t not in ('a1', 'B2')",
        [
            "Seq Scan on m1436  (cost=0.00..59.75 rows=3466 width=4)",
            "  Filter: (t <> ALL ('{a1,B2}'::text[]))",
        ],
    ),
]

ROWS = [
    (
        "select n_distinct, most_common_vals::text, most_common_freqs, histogram_bounds::text, "
        "correlation from pg_stats where tablename = 'm1436' and attname = 't'",
        [
            [
                -0.19314286,
                "{z2,Z4,a1,A3,A5,B1,B2,B4,b6,C0,C2,C3,c5,D1,d3,d4,D6,E0,e2,E4,E5,f1,F3,F5,F6,g0,G2,G4,g6,H0,H1,H3,h5,I1,I2,i4,I6,J0,j2,j3,J5,k1,K3,K4,K6,l0,L2,L4,M1,M3,m5,N2,n4,N6,O0,o3,O5,p1,P4,P6,q0,Q2,Q5,R1,R3,r6,S0,S2,s4,T1,t3,T5,u2,U4,U6,v0,V3,V5,W1,W4,w6,X0,X2,x5,Y1,y3,Y6,Z0,Z1,z3,Z5,Z6,A0,a2,A4,A6,b0,B3,B5,C1}",
                [
                    0.0051428573,
                    0.0051428573,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.004857143,
                    0.0045714285,
                    0.0045714285,
                    0.0045714285,
                    0.0045714285,
                    0.0045714285,
                    0.0045714285,
                    0.0045714285,
                    0.0045714285,
                ],
                "{C4,C6,d0,D2,D5,E1,e3,E6,f2,F4,G1,G3,g5,h2,H4,H6,I3,I5,J1,j4,J6,k0,K2,K5,l3,L5,l6,M0,M2,m4,M6,N0,N3,n5,o1,O2,o4,O6,P0,p2,P5,Q1,Q3,Q4,Q6,r0,R2,R5,S1,S3,s5,S6,t0,T2,T4,U0,u1,U3,U5,V1,V2,v4,V6,w2,W3,w5,x1,X3,x4,X6,Y0,Y4,y5,z104,z120,z137,z153,z17,z186,z202,z22,z236,z252,z269,z285,z301,z318,z334,z350,z367,z383,z40,z416,z432,z449,z465,z481,z498,z65,z81,z99}",
                0.36026233,
            ]
        ],
    ),
    ("select t from h1436 where t = 'A'", [["a"]]),
    ("select count(*) from m1436 where t = 'a1'", [[17]]),
    ("select count(*) from m1436 where t < 'c'", [[231]]),
    ("select count(*) from m1436 where t in ('a1', 'B2', 'zz')", [[34]]),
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


@pytest.mark.backlog_fixed("RP-1838")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_nondeterministic_collation_is_planned(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1838")
@pytest.mark.parametrize("query, expected", ROWS)
def test_a_nondeterministic_collation_returns_postgresqls_rows(
    query: str, expected: list[list[object]], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's rows: ANALYZE's statistics, and the statement's
    answer, under the collation."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert [list(r) for r in answer[1]] == expected
