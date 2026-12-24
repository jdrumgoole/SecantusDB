"""EXPLAIN of a COLLATE (RP-1971): a comparison's, a sort key's, a
grouping key's and a join equality's, as `eval_const_expressions` leaves
each (a constant's collation, a dropped COLLATE of its argument's own, or
a RelabelType) and as the planner prices them (`ineq_histogram_selectivity`
over a histogram of another collation, a resjunk sort entry's width, an
equivalence class whose members are relabelled to its collation).

Every plan and count was measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s objects
(2026-12-24).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn
from tests.backlog.test_rp_found_rp1070 import _ICU_MIXED
from tests.backlog.test_rp_nonnullable import _SETUP as _NONNULLABLE

_DB = "rp1971_collate"

_SETUP = [
    *_NONNULLABLE,
    'create table hc (b text, c text collate "C")',
    "insert into hc select 'k' || g, 'k' || g from generate_series(1, 2000) g",
    "analyze hc",
    *(q.format(t="hi") for q in _ICU_MIXED),
    "analyze hi",
]


@pytest.fixture(scope="module")
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    dsn = _dsn(rust_pg)
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")
        admin.execute(f"create database {_DB}")
    with psycopg.connect(f"{dsn} dbname={_DB}", autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
        yield c
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")


PLANS = [
    (
        "select count(*) from s where s.b collate \"C\" > 'v3'",
        [
            "Aggregate  (cost=7.01..7.02 rows=1 width=8)",
            "  ->  Seq Scan on s  (cost=0.00..6.75 rows=103 width=0)",
            "        Filter: ((b)::text > 'v3'::text)",
        ],
    ),
    (
        "select * from s where b collate \"C\" > 'v3'",
        [
            "Seq Scan on s  (cost=0.00..6.75 rows=103 width=52)",
            "  Filter: ((b)::text > 'v3'::text)",
        ],
    ),
    (
        "select * from s where b > 'v3' collate \"C\"",
        [
            "Seq Scan on s  (cost=0.00..6.75 rows=103 width=52)",
            "  Filter: (b > 'v3'::text COLLATE \"C\")",
        ],
    ),
    (
        "select * from s where b collate \"C\" = 'v3'",
        [
            "Seq Scan on s  (cost=0.00..6.75 rows=34 width=52)",
            "  Filter: ((b)::text = 'v3'::text)",
        ],
    ),
    (
        "select * from s where b collate \"C\" like 'v%'",
        [
            "Seq Scan on s  (cost=0.00..6.75 rows=240 width=52)",
            "  Filter: ((b)::text ~~ 'v%'::text)",
        ],
    ),
    (
        'select * from s order by b collate "C"',
        [
            "Sort  (cost=18.34..19.09 rows=300 width=84)",
            '  Sort Key: b COLLATE "C"',
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=84)",
        ],
    ),
    (
        "select count(*) from e left join s on e.a = s.a where s.b collate \"C\" > 'v3'",
        [
            "Aggregate  (cost=31.08..31.09 rows=1 width=8)",
            "  ->  Hash Join  (cost=8.04..30.82 rows=103 width=0)",
            "        Hash Cond: (e.a = s.a)",
            "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=4)",
            "        ->  Hash  (cost=6.75..6.75 rows=103 width=4)",
            "              ->  Seq Scan on s  (cost=0.00..6.75 rows=103 width=4)",
            "                    Filter: ((b)::text > 'v3'::text)",
        ],
    ),
    (
        "select * from s where (b || 'x') collate \"C\" > 'v3'",
        [
            "Seq Scan on s  (cost=0.00..7.50 rows=100 width=52)",
            "  Filter: (((b || 'x'::text))::text > 'v3'::text)",
        ],
    ),
    (
        "select * from s where b collate \"C\" > 'v3' and a > 100",
        [
            "Seq Scan on s  (cost=0.00..7.50 rows=86 width=52)",
            "  Filter: (((b)::text > 'v3'::text) AND (a > 100))",
        ],
    ),
    (
        'select * from e join s on e.b = s.b collate "C" where s.a > 500',
        [
            "Hash Join  (cost=30.50..83.62 rows=4000 width=80)",
            "  Hash Cond: ((s.b)::text = (e.b)::text)",
            "  ->  Seq Scan on s  (cost=0.00..6.75 rows=50 width=52)",
            "        Filter: (a > 500)",
            "  ->  Hash  (cost=18.00..18.00 rows=1000 width=28)",
            "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
        ],
    ),
    (
        "select * from hc where b < 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1459 width=10)",
            "  Filter: (b < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" < 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1446 width=10)",
            "  Filter: ((b)::text < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b < 'k5' collate \"C\"",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1446 width=10)",
            "  Filter: (b < 'k5'::text COLLATE \"C\")",
        ],
    ),
    (
        "select * from hc where b collate \"default\" < 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1459 width=10)",
            "  Filter: (b < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where c < 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1459 width=10)",
            "  Filter: (c < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where c collate \"default\" < 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1446 width=10)",
            "  Filter: ((c)::text < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where c collate \"C\" < 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1459 width=10)",
            "  Filter: (c < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" like 'k5%'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=101 width=10)",
            "  Filter: ((b)::text ~~ 'k5%'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" = 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1 width=10)",
            "  Filter: ((b)::text = 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b > 'k5' and b collate \"C\" < 'k6'",
        [
            "Seq Scan on hc  (cost=0.00..41.00 rows=417 width=10)",
            "  Filter: ((b > 'k5'::text) AND ((b)::text < 'k6'::text))",
        ],
    ),
    (
        "select * from hc where b collate \"C\" > 'k1999'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=891 width=10)",
            "  Filter: ((b)::text > 'k1999'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" < 'a'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=1 width=10)",
            "  Filter: ((b)::text < 'a'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"POSIX\" >= 'k3'",
        [
            "Seq Scan on hc  (cost=0.00..36.00 rows=772 width=10)",
            "  Filter: ((b)::text >= 'k3'::text)",
        ],
    ),
    (
        "select * from hc where (b || 'z') collate \"C\" < 'k5'",
        [
            "Seq Scan on hc  (cost=0.00..41.00 rows=667 width=10)",
            "  Filter: (((b || 'z'::text))::text < 'k5'::text)",
        ],
    ),
    (
        'select * from s order by b collate "C" desc',
        [
            "Sort  (cost=18.34..19.09 rows=300 width=84)",
            '  Sort Key: b COLLATE "C" DESC',
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=84)",
        ],
    ),
    (
        'select a from s order by b collate "C"',
        [
            "Sort  (cost=18.34..19.09 rows=300 width=36)",
            '  Sort Key: ((b)::text) COLLATE "C"',
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=36)",
        ],
    ),
    (
        'select * from s order by b collate "C", a',
        [
            "Sort  (cost=18.34..19.09 rows=300 width=84)",
            '  Sort Key: b COLLATE "C", a',
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=84)",
        ],
    ),
    (
        'select b from s order by b collate "C"',
        [
            "Sort  (cost=18.34..19.09 rows=300 width=35)",
            '  Sort Key: b COLLATE "C"',
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=35)",
        ],
    ),
    (
        "select * from s order by (b || 'x') collate \"C\"",
        [
            "Sort  (cost=19.09..19.84 rows=300 width=84)",
            "  Sort Key: (((b || 'x'::text))::text) COLLATE \"C\"",
            "  ->  Seq Scan on s  (cost=0.00..6.75 rows=300 width=84)",
        ],
    ),
    (
        'select * from s order by b collate "POSIX" nulls first',
        [
            "Sort  (cost=18.34..19.09 rows=300 width=84)",
            '  Sort Key: b COLLATE "POSIX" NULLS FIRST',
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=84)",
        ],
    ),
    (
        "select * from s order by b::varchar",
        [
            "Sort  (cost=18.34..19.09 rows=300 width=84)",
            "  Sort Key: b",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=84)",
        ],
    ),
    (
        "select a from s order by b::varchar",
        [
            "Sort  (cost=18.34..19.09 rows=300 width=36)",
            "  Sort Key: ((b)::character varying)",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=36)",
        ],
    ),
    (
        "select * from hc order by c",
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=10)",
            '  Sort Key: c COLLATE "C"',
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
    (
        "select c from hc order by c desc",
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=5)",
            '  Sort Key: c COLLATE "C" DESC',
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=5)",
        ],
    ),
    (
        "select b from hc order by c",
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=10)",
            '  Sort Key: c COLLATE "C"',
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
    (
        "select * from hc order by c::varchar",
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=42)",
            '  Sort Key: c COLLATE "C"',
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=42)",
        ],
    ),
    (
        'select * from hc order by c collate "default"',
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=42)",
            "  Sort Key: c",
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=42)",
        ],
    ),
    (
        'select * from hc order by b collate "default"',
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=15)",
            "  Sort Key: b",
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=15)",
        ],
    ),
    (
        'select * from hc order by c collate "C"',
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=15)",
            '  Sort Key: c COLLATE "C"',
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=15)",
        ],
    ),
    (
        'select b as x from s order by b collate "C" limit 5',
        [
            "Limit  (cost=10.98..11.00 rows=5 width=35)",
            "  ->  Sort  (cost=10.98..11.73 rows=300 width=35)",
            '        Sort Key: b COLLATE "C"',
            "        ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=35)",
        ],
    ),
    (
        'select b collate "C", count(*) from s group by 1',
        [
            "HashAggregate  (cost=7.50..7.57 rows=7 width=40)",
            "  Group Key: (b)::text",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=32)",
        ],
    ),
    (
        "select distinct b from s",
        [
            "HashAggregate  (cost=6.75..6.82 rows=7 width=3)",
            "  Group Key: b",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=3)",
        ],
    ),
    (
        'select lower(b) collate "C", count(*) from s group by 1',
        [
            "HashAggregate  (cost=8.25..8.34 rows=7 width=40)",
            "  Group Key: (lower(b))::text",
            "  ->  Seq Scan on s  (cost=0.00..6.75 rows=300 width=32)",
        ],
    ),
    (
        'select b collate "C", count(*) from s group by b collate "C"',
        [
            "HashAggregate  (cost=7.50..7.57 rows=7 width=40)",
            "  Group Key: (b)::text",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=32)",
        ],
    ),
    (
        'select count(*) from s group by b collate "POSIX"',
        [
            "HashAggregate  (cost=7.50..7.57 rows=7 width=40)",
            "  Group Key: (b)::text",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=32)",
        ],
    ),
    (
        'select * from e join s on e.b collate "C" = s.b',
        [
            "Hash Join  (cost=30.50..314.75 rows=24000 width=80)",
            "  Hash Cond: ((s.b)::text = (e.b)::text)",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=52)",
            "  ->  Hash  (cost=18.00..18.00 rows=1000 width=28)",
            "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
        ],
    ),
    (
        'select * from e join s on e.b = s.b collate "POSIX"',
        [
            "Hash Join  (cost=30.50..314.75 rows=24000 width=80)",
            "  Hash Cond: ((s.b)::text = (e.b)::text)",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=52)",
            "  ->  Hash  (cost=18.00..18.00 rows=1000 width=28)",
            "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
        ],
    ),
    (
        'select count(*) from e join s on e.b = s.b collate "C"',
        [
            "Aggregate  (cost=374.75..374.76 rows=1 width=8)",
            "  ->  Hash Join  (cost=30.50..314.75 rows=24000 width=0)",
            "        Hash Cond: ((s.b)::text = (e.b)::text)",
            "        ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=3)",
            "        ->  Hash  (cost=18.00..18.00 rows=1000 width=3)",
            "              ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=3)",
        ],
    ),
    (
        'select * from e left join s on e.b = s.b collate "C"',
        [
            "Hash Right Join  (cost=30.50..314.75 rows=24000 width=80)",
            "  Hash Cond: ((s.b)::text = e.b)",
            "  ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=52)",
            "  ->  Hash  (cost=18.00..18.00 rows=1000 width=28)",
            "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
        ],
    ),
    (
        'select * from e join s on e.b = s.b collate "C" and e.a = s.a',
        [
            "Hash Join  (cost=10.50..36.24 rows=24 width=80)",
            "  Hash Cond: (((e.b)::text = (s.b)::text) AND (e.a = s.a))",
            "  ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
            "  ->  Hash  (cost=6.00..6.00 rows=300 width=52)",
            "        ->  Seq Scan on s  (cost=0.00..6.00 rows=300 width=52)",
        ],
    ),
    (
        'select * from e join hc on e.b = hc.c collate "C"',
        [
            "Hash Join  (cost=56.00..87.75 rows=1000 width=38)",
            "  Hash Cond: ((e.b)::text = hc.c)",
            "  ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
            "  ->  Hash  (cost=31.00..31.00 rows=2000 width=10)",
            "        ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
    (
        'select * from e join hc on e.b collate "default" = hc.c',
        [
            "Hash Join  (cost=56.00..87.75 rows=1000 width=38)",
            "  Hash Cond: (e.b = (hc.c)::text)",
            "  ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=28)",
            "  ->  Hash  (cost=31.00..31.00 rows=2000 width=10)",
            "        ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
]

VERBOSE = [
    (
        "select count(*) from s where s.b collate \"C\" > 'v3'",
        [
            "Aggregate",
            "  Output: count(*)",
            "  ->  Seq Scan on public.s",
            "        Output: a, b, f, ar, j",
            "        Filter: ((s.b)::text > 'v3'::text)",
        ],
    ),
    (
        "select * from s where b collate \"C\" > 'v3'",
        [
            "Seq Scan on public.s",
            "  Output: a, b, f, ar, j",
            "  Filter: ((s.b)::text > 'v3'::text)",
        ],
    ),
    (
        "select * from s where b > 'v3' collate \"C\"",
        [
            "Seq Scan on public.s",
            "  Output: a, b, f, ar, j",
            "  Filter: (s.b > 'v3'::text COLLATE \"C\")",
        ],
    ),
    (
        "select * from s where b collate \"C\" = 'v3'",
        [
            "Seq Scan on public.s",
            "  Output: a, b, f, ar, j",
            "  Filter: ((s.b)::text = 'v3'::text)",
        ],
    ),
    (
        "select * from s where b collate \"C\" like 'v%'",
        [
            "Seq Scan on public.s",
            "  Output: a, b, f, ar, j",
            "  Filter: ((s.b)::text ~~ 'v%'::text)",
        ],
    ),
    (
        'select * from s order by b collate "C"',
        [
            "Sort",
            "  Output: a, b, f, ar, j, ((b)::text)",
            '  Sort Key: s.b COLLATE "C"',
            "  ->  Seq Scan on public.s",
            "        Output: a, b, f, ar, j, b",
        ],
    ),
    (
        "select * from s where (b || 'x') collate \"C\" > 'v3'",
        [
            "Seq Scan on public.s",
            "  Output: a, b, f, ar, j",
            "  Filter: (((s.b || 'x'::text))::text > 'v3'::text)",
        ],
    ),
    (
        "select * from s where b collate \"C\" > 'v3' and a > 100",
        [
            "Seq Scan on public.s",
            "  Output: a, b, f, ar, j",
            "  Filter: (((s.b)::text > 'v3'::text) AND (s.a > 100))",
        ],
    ),
    (
        'select * from e join s on e.b = s.b collate "C" where s.a > 500',
        [
            "Hash Join",
            "  Output: e.a, e.b, e.ar, s.a, s.b, s.f, s.ar, s.j",
            "  Hash Cond: ((s.b)::text = (e.b)::text)",
            "  ->  Seq Scan on public.s",
            "        Output: s.a, s.b, s.f, s.ar, s.j",
            "        Filter: (s.a > 500)",
            "  ->  Hash",
            "        Output: e.a, e.b, e.ar",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b, e.ar",
        ],
    ),
    (
        "select * from hc where b < 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: (hc.b < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" < 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.b)::text < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b < 'k5' collate \"C\"",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: (hc.b < 'k5'::text COLLATE \"C\")",
        ],
    ),
    (
        "select * from hc where b collate \"default\" < 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: (hc.b < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where c < 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: (hc.c < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where c collate \"default\" < 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.c)::text < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where c collate \"C\" < 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: (hc.c < 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" like 'k5%'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.b)::text ~~ 'k5%'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" = 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.b)::text = 'k5'::text)",
        ],
    ),
    (
        "select * from hc where b > 'k5' and b collate \"C\" < 'k6'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.b > 'k5'::text) AND ((hc.b)::text < 'k6'::text))",
        ],
    ),
    (
        "select * from hc where b collate \"C\" > 'k1999'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.b)::text > 'k1999'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"C\" < 'a'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.b)::text < 'a'::text)",
        ],
    ),
    (
        "select * from hc where b collate \"POSIX\" >= 'k3'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: ((hc.b)::text >= 'k3'::text)",
        ],
    ),
    (
        "select * from hc where (b || 'z') collate \"C\" < 'k5'",
        [
            "Seq Scan on public.hc",
            "  Output: b, c",
            "  Filter: (((hc.b || 'z'::text))::text < 'k5'::text)",
        ],
    ),
    (
        'select * from s order by b collate "C" desc',
        [
            "Sort",
            "  Output: a, b, f, ar, j, ((b)::text)",
            '  Sort Key: s.b COLLATE "C" DESC',
            "  ->  Seq Scan on public.s",
            "        Output: a, b, f, ar, j, b",
        ],
    ),
    (
        'select a from s order by b collate "C"',
        [
            "Sort",
            "  Output: a, ((b)::text)",
            '  Sort Key: ((s.b)::text) COLLATE "C"',
            "  ->  Seq Scan on public.s",
            "        Output: a, b",
        ],
    ),
    (
        'select * from s order by b collate "C", a',
        [
            "Sort",
            "  Output: a, b, f, ar, j, ((b)::text)",
            '  Sort Key: s.b COLLATE "C", s.a',
            "  ->  Seq Scan on public.s",
            "        Output: a, b, f, ar, j, b",
        ],
    ),
    (
        'select b from s order by b collate "C"',
        [
            "Sort",
            "  Output: b, ((b)::text)",
            '  Sort Key: s.b COLLATE "C"',
            "  ->  Seq Scan on public.s",
            "        Output: b, b",
        ],
    ),
    (
        "select * from s order by (b || 'x') collate \"C\"",
        [
            "Sort",
            "  Output: a, b, f, ar, j, (((b || 'x'::text))::text)",
            "  Sort Key: (((s.b || 'x'::text))::text) COLLATE \"C\"",
            "  ->  Seq Scan on public.s",
            "        Output: a, b, f, ar, j, (b || 'x'::text)",
        ],
    ),
    (
        'select * from s order by b collate "POSIX" nulls first',
        [
            "Sort",
            "  Output: a, b, f, ar, j, ((b)::text)",
            '  Sort Key: s.b COLLATE "POSIX" NULLS FIRST',
            "  ->  Seq Scan on public.s",
            "        Output: a, b, f, ar, j, b",
        ],
    ),
    (
        "select * from s order by b::varchar",
        [
            "Sort",
            "  Output: a, b, f, ar, j, ((b)::character varying)",
            "  Sort Key: s.b",
            "  ->  Seq Scan on public.s",
            "        Output: a, b, f, ar, j, (b)::character varying",
        ],
    ),
    (
        "select a from s order by b::varchar",
        [
            "Sort",
            "  Output: a, ((b)::character varying)",
            "  Sort Key: ((s.b)::character varying)",
            "  ->  Seq Scan on public.s",
            "        Output: a, (b)::character varying",
        ],
    ),
    (
        "select * from hc order by c",
        [
            "Sort",
            "  Output: b, c",
            '  Sort Key: hc.c COLLATE "C"',
            "  ->  Seq Scan on public.hc",
            "        Output: b, c",
        ],
    ),
    (
        "select c from hc order by c desc",
        [
            "Sort",
            "  Output: c",
            '  Sort Key: hc.c COLLATE "C" DESC',
            "  ->  Seq Scan on public.hc",
            "        Output: c",
        ],
    ),
    (
        "select b from hc order by c",
        [
            "Sort",
            "  Output: b, c",
            '  Sort Key: hc.c COLLATE "C"',
            "  ->  Seq Scan on public.hc",
            "        Output: b, c",
        ],
    ),
    (
        "select * from hc order by c::varchar",
        [
            "Sort",
            "  Output: b, c, ((c)::character varying)",
            '  Sort Key: hc.c COLLATE "C"',
            "  ->  Seq Scan on public.hc",
            "        Output: b, c, (c)::character varying",
        ],
    ),
    (
        'select * from hc order by c collate "default"',
        [
            "Sort",
            "  Output: b, c, ((c)::text)",
            "  Sort Key: hc.c",
            "  ->  Seq Scan on public.hc",
            "        Output: b, c, c",
        ],
    ),
    (
        'select * from hc order by b collate "default"',
        [
            "Sort",
            "  Output: b, c, b",
            "  Sort Key: hc.b",
            "  ->  Seq Scan on public.hc",
            "        Output: b, c, b",
        ],
    ),
    (
        'select * from hc order by c collate "C"',
        [
            "Sort",
            "  Output: b, c, c",
            '  Sort Key: hc.c COLLATE "C"',
            "  ->  Seq Scan on public.hc",
            "        Output: b, c, c",
        ],
    ),
    (
        'select b as x from s order by b collate "C" limit 5',
        [
            "Limit",
            "  Output: b, ((b)::text)",
            "  ->  Sort",
            "        Output: b, ((b)::text)",
            '        Sort Key: s.b COLLATE "C"',
            "        ->  Seq Scan on public.s",
            "              Output: b, b",
        ],
    ),
    (
        'select b collate "C", count(*) from s group by 1',
        [
            "HashAggregate",
            "  Output: ((b)::text), count(*)",
            "  Group Key: (s.b)::text",
            "  ->  Seq Scan on public.s",
            "        Output: b",
        ],
    ),
    (
        'select lower(b) collate "C", count(*) from s group by 1',
        [
            "HashAggregate",
            "  Output: ((lower(b))::text), count(*)",
            "  Group Key: (lower(s.b))::text",
            "  ->  Seq Scan on public.s",
            "        Output: lower(b)",
        ],
    ),
    (
        'select b collate "C" from s group by 1 order by 1',
        [
            "Sort",
            "  Output: ((b)::text)",
            '  Sort Key: ((s.b)::text) COLLATE "C"',
            "  ->  HashAggregate",
            "        Output: ((b)::text)",
            "        Group Key: (s.b)::text",
            "        ->  Seq Scan on public.s",
            "              Output: b",
        ],
    ),
    (
        'select b collate "C", count(*) from s group by b collate "C"',
        [
            "HashAggregate",
            "  Output: ((b)::text), count(*)",
            "  Group Key: (s.b)::text",
            "  ->  Seq Scan on public.s",
            "        Output: b",
        ],
    ),
    (
        'select count(*) from s group by b collate "POSIX"',
        [
            "HashAggregate",
            "  Output: count(*), ((b)::text)",
            "  Group Key: (s.b)::text",
            "  ->  Seq Scan on public.s",
            "        Output: b",
        ],
    ),
    (
        'select * from e join s on e.b collate "C" = s.b',
        [
            "Hash Join",
            "  Output: e.a, e.b, e.ar, s.a, s.b, s.f, s.ar, s.j",
            "  Hash Cond: ((s.b)::text = (e.b)::text)",
            "  ->  Seq Scan on public.s",
            "        Output: s.a, s.b, s.f, s.ar, s.j",
            "  ->  Hash",
            "        Output: e.a, e.b, e.ar",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b, e.ar",
        ],
    ),
    (
        'select * from e join s on e.b = s.b collate "POSIX"',
        [
            "Hash Join",
            "  Output: e.a, e.b, e.ar, s.a, s.b, s.f, s.ar, s.j",
            "  Hash Cond: ((s.b)::text = (e.b)::text)",
            "  ->  Seq Scan on public.s",
            "        Output: s.a, s.b, s.f, s.ar, s.j",
            "  ->  Hash",
            "        Output: e.a, e.b, e.ar",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b, e.ar",
        ],
    ),
    (
        'select * from e left join s on e.b = s.b collate "C"',
        [
            "Hash Right Join",
            "  Output: e.a, e.b, e.ar, s.a, s.b, s.f, s.ar, s.j",
            "  Hash Cond: ((s.b)::text = e.b)",
            "  ->  Seq Scan on public.s",
            "        Output: s.a, s.b, s.f, s.ar, s.j",
            "  ->  Hash",
            "        Output: e.a, e.b, e.ar",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b, e.ar",
        ],
    ),
    (
        'select * from e join s on e.b = s.b collate "C" and e.a = s.a',
        [
            "Hash Join",
            "  Output: e.a, e.b, e.ar, s.a, s.b, s.f, s.ar, s.j",
            "  Hash Cond: (((e.b)::text = (s.b)::text) AND (e.a = s.a))",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b, e.ar",
            "  ->  Hash",
            "        Output: s.a, s.b, s.f, s.ar, s.j",
            "        ->  Seq Scan on public.s",
            "              Output: s.a, s.b, s.f, s.ar, s.j",
        ],
    ),
    (
        'select * from e join hc on e.b = hc.c collate "C"',
        [
            "Hash Join",
            "  Output: e.a, e.b, e.ar, hc.b, hc.c",
            "  Hash Cond: ((e.b)::text = hc.c)",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b, e.ar",
            "  ->  Hash",
            "        Output: hc.b, hc.c",
            "        ->  Seq Scan on public.hc",
            "              Output: hc.b, hc.c",
        ],
    ),
    (
        'select * from e join hc on e.b collate "default" = hc.c',
        [
            "Hash Join",
            "  Output: e.a, e.b, e.ar, hc.b, hc.c",
            "  Hash Cond: (e.b = (hc.c)::text)",
            "  ->  Seq Scan on public.e",
            "        Output: e.a, e.b, e.ar",
            "  ->  Hash",
            "        Output: hc.b, hc.c",
            "        ->  Seq Scan on public.hc",
            "              Output: hc.b, hc.c",
        ],
    ),
]

ROWS = [
    ("select count(*) from s where s.b collate \"C\" > 'v3'", 1),
    ("select * from s where b collate \"C\" > 'v3'", 103),
    ("select * from s where b > 'v3' collate \"C\"", 103),
    ("select * from s where b collate \"C\" = 'v3'", 34),
    ("select * from s where b collate \"C\" like 'v%'", 240),
    ('select * from s order by b collate "C"', 300),
    ("select count(*) from e left join s on e.a = s.a where s.b collate \"C\" > 'v3'", 1),
    ("select * from s where (b || 'x') collate \"C\" > 'v3'", 137),
    ("select * from s where b collate \"C\" > 'v3' and a > 100", 86),
    ('select * from e join s on e.b = s.b collate "C" where s.a > 500', 4000),
    ("select * from hc where b < 'k5'", 1445),
    ("select * from hc where b collate \"C\" < 'k5'", 1445),
    ("select * from hc where b < 'k5' collate \"C\"", 1445),
    ("select * from hc where b collate \"default\" < 'k5'", 1445),
    ("select * from hc where c < 'k5'", 1445),
    ("select * from hc where c collate \"default\" < 'k5'", 1445),
    ("select * from hc where c collate \"C\" < 'k5'", 1445),
    ("select * from hc where b collate \"C\" like 'k5%'", 111),
    ("select * from hc where b collate \"C\" = 'k5'", 1),
    ("select * from hc where b > 'k5' and b collate \"C\" < 'k6'", 110),
    ("select * from hc where b collate \"C\" > 'k1999'", 889),
    ("select * from hc where b collate \"C\" < 'a'", 0),
    ("select * from hc where b collate \"POSIX\" >= 'k3'", 777),
    ("select * from hc where (b || 'z') collate \"C\" < 'k5'", 1445),
    ('select * from s order by b collate "C" desc', 300),
    ('select a from s order by b collate "C"', 300),
    ('select * from s order by b collate "C", a', 300),
    ('select b from s order by b collate "C"', 300),
    ("select * from s order by (b || 'x') collate \"C\"", 300),
    ('select * from s order by b collate "POSIX" nulls first', 300),
    ("select * from s order by b::varchar", 300),
    ("select a from s order by b::varchar", 300),
    ("select * from hc order by c", 2000),
    ("select c from hc order by c desc", 2000),
    ("select b from hc order by c", 2000),
    ("select * from hc order by c::varchar", 2000),
    ('select * from hc order by c collate "default"', 2000),
    ('select * from hc order by b collate "default"', 2000),
    ('select * from hc order by c collate "C"', 2000),
    ('select b as x from s order by b collate "C" limit 5', 5),
    ('select distinct b collate "C" from s', 8),
    ('select b collate "C", count(*) from s group by 1', 8),
    ("select distinct lower(b) from s", 8),
    ("select distinct b::varchar from s", 8),
    ("select distinct b from s", 8),
    ('select lower(b) collate "C", count(*) from s group by 1', 8),
    ('select b collate "C" from s group by 1 order by 1', 8),
    ('select b collate "C", count(*) from s group by b collate "C"', 8),
    ('select count(*) from s group by b collate "POSIX"', 8),
    ('select * from e join s on e.b collate "C" = s.b', 24000),
    ('select * from e join s on e.b = s.b collate "POSIX"', 24000),
    ('select count(*) from e join s on e.b = s.b collate "C"', 1),
    ('select * from e left join s on e.b = s.b collate "C"', 24300),
    ('select * from e join s on e.b = s.b collate "C" and e.a = s.a', 26),
    ('select * from e join hc on e.b = hc.c collate "C"', 0),
    ('select * from e join hc on e.b collate "default" = hc.c', 0),
]


# A sort key names a collation that is not its type's
# (`show_sortorder_options`, RP-1820): a column's declared one too, at a
# join's Sort and under VERBOSE; a Group Key does not (`show_grouping_keys`).
SORT_KEY_PLANS = [
    (
        "select * from hc order by b, c",
        [
            "Sort  (cost=140.66..145.66 rows=2000 width=10)",
            '  Sort Key: b, c COLLATE "C"',
            "  ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
    (
        "select * from hc order by c || 'x'",
        [
            "Sort  (cost=145.66..150.66 rows=2000 width=42)",
            "  Sort Key: ((c || 'x'::text)) COLLATE \"C\"",
            "  ->  Seq Scan on hc  (cost=0.00..36.00 rows=2000 width=42)",
        ],
    ),
    (
        "select e.a, hc.c from e join hc on e.b = hc.b order by hc.c",
        [
            "Sort  (cost=137.58..140.08 rows=1000 width=9)",
            '  Sort Key: hc.c COLLATE "C"',
            "  ->  Hash Join  (cost=56.00..87.75 rows=1000 width=9)",
            "        Hash Cond: (e.b = hc.b)",
            "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=7)",
            "        ->  Hash  (cost=31.00..31.00 rows=2000 width=10)",
            "              ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
    (
        "select e.a, hc.c from e join hc on e.b = hc.b order by hc.c desc",
        [
            "Sort  (cost=137.58..140.08 rows=1000 width=9)",
            '  Sort Key: hc.c COLLATE "C" DESC',
            "  ->  Hash Join  (cost=56.00..87.75 rows=1000 width=9)",
            "        Hash Cond: (e.b = hc.b)",
            "        ->  Seq Scan on e  (cost=0.00..18.00 rows=1000 width=7)",
            "        ->  Hash  (cost=31.00..31.00 rows=2000 width=10)",
            "              ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
    (
        "select * from hc order by c desc limit 4",
        [
            "Limit  (cost=61.00..61.01 rows=4 width=10)",
            "  ->  Sort  (cost=61.00..66.00 rows=2000 width=10)",
            '        Sort Key: c COLLATE "C" DESC',
            "        ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=10)",
        ],
    ),
    (
        "select c, count(*) from hc group by c order by c",
        [
            "GroupAggregate  (cost=140.66..175.66 rows=2000 width=13)",
            "  Group Key: c",
            "  ->  Sort  (cost=140.66..145.66 rows=2000 width=5)",
            '        Sort Key: c COLLATE "C"',
            "        ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=5)",
        ],
    ),
    (
        "select c, count(*) from hc group by c order by c desc",
        [
            "GroupAggregate  (cost=140.66..175.66 rows=2000 width=13)",
            "  Group Key: c",
            "  ->  Sort  (cost=140.66..145.66 rows=2000 width=5)",
            '        Sort Key: c COLLATE "C" DESC',
            "        ->  Seq Scan on hc  (cost=0.00..31.00 rows=2000 width=5)",
        ],
    ),
]

SORT_KEY_VERBOSE = [
    (
        "select * from hc order by b, c",
        [
            "Sort",
            "  Output: b, c",
            '  Sort Key: hc.b, hc.c COLLATE "C"',
            "  ->  Seq Scan on public.hc",
            "        Output: b, c",
        ],
    ),
    (
        "select * from hc order by c || 'x'",
        [
            "Sort",
            "  Output: b, c, ((c || 'x'::text))",
            "  Sort Key: ((hc.c || 'x'::text)) COLLATE \"C\"",
            "  ->  Seq Scan on public.hc",
            "        Output: b, c, (c || 'x'::text)",
        ],
    ),
    (
        "select e.a, hc.c from e join hc on e.b = hc.b order by hc.c",
        [
            "Sort",
            "  Output: e.a, hc.c",
            '  Sort Key: hc.c COLLATE "C"',
            "  ->  Hash Join",
            "        Output: e.a, hc.c",
            "        Hash Cond: (e.b = hc.b)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b, e.ar",
            "        ->  Hash",
            "              Output: hc.c, hc.b",
            "              ->  Seq Scan on public.hc",
            "                    Output: hc.c, hc.b",
        ],
    ),
    (
        "select e.a, hc.c from e join hc on e.b = hc.b order by hc.c desc",
        [
            "Sort",
            "  Output: e.a, hc.c",
            '  Sort Key: hc.c COLLATE "C" DESC',
            "  ->  Hash Join",
            "        Output: e.a, hc.c",
            "        Hash Cond: (e.b = hc.b)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b, e.ar",
            "        ->  Hash",
            "              Output: hc.c, hc.b",
            "              ->  Seq Scan on public.hc",
            "                    Output: hc.c, hc.b",
        ],
    ),
    (
        "select * from hc order by c desc limit 4",
        [
            "Limit",
            "  Output: b, c",
            "  ->  Sort",
            "        Output: b, c",
            '        Sort Key: hc.c COLLATE "C" DESC',
            "        ->  Seq Scan on public.hc",
            "              Output: b, c",
        ],
    ),
    (
        "select c, count(*) from hc group by c order by c",
        [
            "GroupAggregate",
            "  Output: c, count(*)",
            "  Group Key: hc.c",
            "  ->  Sort",
            "        Output: c",
            '        Sort Key: hc.c COLLATE "C"',
            "        ->  Seq Scan on public.hc",
            "              Output: c",
        ],
    ),
    (
        "select c, count(*) from hc group by c order by c desc",
        [
            "GroupAggregate",
            "  Output: c, count(*)",
            "  Group Key: hc.c",
            "  ->  Sort",
            "        Output: c",
            '        Sort Key: hc.c COLLATE "C" DESC',
            "        ->  Seq Scan on public.hc",
            "              Output: c",
        ],
    ),
    (
        "select e.a, hc.c from e join hc on e.b = hc.b order by hc.c limit 3",
        [
            "Limit",
            "  Output: e.a, hc.c",
            "  ->  Sort",
            "        Output: e.a, hc.c",
            '        Sort Key: hc.c COLLATE "C"',
            "        ->  Hash Join",
            "              Output: e.a, hc.c",
            "              Hash Cond: (e.b = hc.b)",
            "              ->  Seq Scan on public.e",
            "                    Output: e.a, e.b, e.ar",
            "              ->  Hash",
            "                    Output: hc.c, hc.b",
            "                    ->  Seq Scan on public.hc",
            "                          Output: hc.c, hc.b",
        ],
    ),
    (
        "select e.a, hc.c from e join hc on e.b = hc.b order by hc.c desc, e.a",
        [
            "Sort",
            "  Output: e.a, hc.c",
            '  Sort Key: hc.c COLLATE "C" DESC, e.a',
            "  ->  Hash Join",
            "        Output: e.a, hc.c",
            "        Hash Cond: (e.b = hc.b)",
            "        ->  Seq Scan on public.e",
            "              Output: e.a, e.b, e.ar",
            "        ->  Hash",
            "              Output: hc.c, hc.b",
            "              ->  Seq Scan on public.hc",
            "                    Output: hc.c, hc.b",
        ],
    ),
]

# An index is read only under its clause's collation
# (`IndexCollMatchesExprColl`, RP-1807): a COLLATE of the ICU column's own
# collation is dropped, and the index serves it; any other is a filter.
ICU_PLANS = [
    (
        "select b from hi where t = 'x1'",
        [
            "Bitmap Heap Scan on hi  (cost=4.43..13.68 rows=20 width=4)",
            "  Recheck Cond: (t = 'x1'::text)",
            "  ->  Bitmap Index Scan on hi_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = 'x1'::text)",
        ],
    ),
    (
        "select b from hi where t = 'x1' collate \"C\"",
        [
            "Seq Scan on hi  (cost=0.00..34.38 rows=20 width=4)",
            "  Filter: (t = 'x1'::text COLLATE \"C\")",
        ],
    ),
    (
        "select b from hi where t collate \"C\" = 'x1'",
        [
            "Seq Scan on hi  (cost=0.00..34.38 rows=20 width=4)",
            "  Filter: ((t)::text = 'x1'::text)",
        ],
    ),
    (
        "select b from hi where t collate \"en-x-icu\" = 'x1'",
        [
            "Bitmap Heap Scan on hi  (cost=4.43..13.68 rows=20 width=4)",
            "  Recheck Cond: (t = 'x1'::text)",
            "  ->  Bitmap Index Scan on hi_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = 'x1'::text)",
        ],
    ),
    (
        "select b from hi where t = 'x1' collate \"en-x-icu\"",
        [
            "Bitmap Heap Scan on hi  (cost=4.43..13.68 rows=20 width=4)",
            "  Recheck Cond: (t = 'x1'::text COLLATE \"en-x-icu\")",
            "  ->  Bitmap Index Scan on hi_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = 'x1'::text COLLATE \"en-x-icu\")",
        ],
    ),
    (
        "select b from hi where t < 'x5' collate \"C\"",
        [
            "Seq Scan on hi  (cost=0.00..34.38 rows=921 width=4)",
            "  Filter: (t < 'x5'::text COLLATE \"C\")",
        ],
    ),
    (
        "select b from hi where t > 'x9' collate \"POSIX\"",
        [
            "Seq Scan on hi  (cost=0.00..34.38 rows=209 width=4)",
            "  Filter: (t > 'x9'::text COLLATE \"POSIX\")",
        ],
    ),
    (
        'select * from hi order by t collate "C" limit 3',
        [
            "Limit  (cost=55.54..55.54 rows=3 width=39)",
            "  ->  Sort  (cost=55.54..60.61 rows=2030 width=39)",
            '        Sort Key: t COLLATE "C"',
            "        ->  Seq Scan on hi  (cost=0.00..29.30 rows=2030 width=39)",
        ],
    ),
    (
        "select b from hi where t collate \"en-x-icu\" = 'é'",
        [
            "Bitmap Heap Scan on hi  (cost=4.30..11.14 rows=3 width=4)",
            "  Recheck Cond: (t = 'é'::text)",
            "  ->  Bitmap Index Scan on hi_t  (cost=0.00..4.30 rows=3 width=0)",
            "        Index Cond: (t = 'é'::text)",
        ],
    ),
    (
        "select b from hi where t collate \"en-x-icu\" <> 'x1'",
        [
            "Seq Scan on hi  (cost=0.00..34.38 rows=2010 width=4)",
            "  Filter: (t <> 'x1'::text)",
        ],
    ),
]

ICU_ROWS = [
    ("select b from hi where t = 'x1'", 20),
    ("select b from hi where t = 'x1' collate \"C\"", 20),
    ("select b from hi where t collate \"C\" = 'x1'", 20),
    ("select b from hi where t collate \"en-x-icu\" = 'x1'", 20),
    ("select b from hi where t = 'x1' collate \"en-x-icu\"", 20),
    ("select b from hi where t < 'x5' collate \"C\"", 921),
    ("select b from hi where t > 'x9' collate \"POSIX\"", 209),
    ('select * from hi order by t collate "C" limit 3', 3),
    ("select b from hi where t collate \"en-x-icu\" = 'é'", 3),
    ("select b from hi where t collate \"en-x-icu\" <> 'x1'", 2010),
]


@pytest.mark.backlog_fixed("RP-1971")
@pytest.mark.parametrize("query, expected", PLANS)
def test_explain_of_a_collate(query: str, expected: list[str], conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20's plan, costs on."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1971")
@pytest.mark.parametrize("query, expected", VERBOSE)
def test_explain_verbose_of_a_collate(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's VERBOSE plan: a COLLATE's resjunk entries."""
    answer = pg_answer(conn, f"explain (verbose, costs off) {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1971")
@pytest.mark.parametrize("query, expected", ROWS)
def test_a_collates_rows(query: str, expected: int, conn: psycopg.Connection) -> None:
    """PostgreSQL 15.20's row count: a COLLATE the planner drops from an
    equality, or prices by another collation's histogram, keeps the rows."""
    assert pg_answer(conn, f"select count(*) from ({query}) t") == ("ok", [(expected,)])


@pytest.mark.backlog_fixed("RP-1820")
@pytest.mark.parametrize("query, expected", SORT_KEY_PLANS)
def test_explain_a_sort_key_names_its_collation(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs on."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1820")
@pytest.mark.parametrize("query, expected", SORT_KEY_VERBOSE)
def test_explain_verbose_a_sort_key_names_its_collation(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's VERBOSE plan."""
    answer = pg_answer(conn, f"explain (verbose, costs off) {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1807")
@pytest.mark.parametrize("query, expected", ICU_PLANS)
def test_explain_an_index_serves_only_its_collation(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs on."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1807")
@pytest.mark.parametrize("query, expected", ICU_ROWS)
def test_an_icu_columns_rows_under_a_collate(
    query: str, expected: int, conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's row count."""
    assert pg_answer(conn, f"select count(*) from ({query}) t") == ("ok", [(expected,)])
