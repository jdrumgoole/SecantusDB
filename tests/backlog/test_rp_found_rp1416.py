"""What was found while working RP-1416 (a scan filtered by a numeric,
timestamp or float8 comparison that lowers to several arms).

Each expected answer was measured on a fresh private PostgreSQL 15.20
cluster in C.UTF-8.
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_M = [
    "create table m (c numeric, d timestamp, f float8)",
    "insert into m select g % 10, timestamp '2020-01-01' + (g % 10) * interval '1 day', g % 10"
    " from generate_series(1, 1000) g",
    "analyze m",
]


@pytest.mark.backlog("RP-1969")
def test_pg_stats_has_a_row_for_timestamp_and_numeric_columns(rust_pg: object) -> None:
    """PostgreSQL 15.20 shows a `pg_stats` row for every analysed column of
    `m`; this server shows `f`'s alone (RP-1969)."""
    days = ",".join(f'"2020-01-{d:02} 00:00:00"' for d in range(1, 11))
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres") as c:
        try:
            for s in _M:
                c.execute(s)
            rows = c.execute(
                "select attname, null_frac, avg_width, n_distinct,"
                " most_common_vals::text from pg_stats"
                " where tablename = 'm' order by attname"
            ).fetchall()
        finally:
            c.rollback()
    assert rows == [
        ("c", 0.0, 4, 10.0, "{0,1,2,3,4,5,6,7,8,9}"),
        ("d", 0.0, 8, 10.0, "{" + days + "}"),
        ("f", 0.0, 8, 10.0, "{0,1,2,3,4,5,6,7,8,9}"),
    ]
