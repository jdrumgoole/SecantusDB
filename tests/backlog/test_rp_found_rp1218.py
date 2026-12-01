"""Regression test of the divergence found while working RP-1218 (a
non-public domain's RENAME was a silent no-op): RP-1365, a `DROP TYPE` /
`DROP DOMAIN` of a missing type carried a statement position PostgreSQL
does not report, and `public.nosuch` lost its qualifier in the message.

An answer is `(sqlstate, message, position)`. The expected answers were
measured on PostgreSQL 15.20.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop schema if exists s1218 cascade")


def answers(dsn: str, statements: list[str]) -> list[Any]:
    out: list[Any] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop schema if exists s1218 cascade")
        c.execute("create schema s1218")
        for q in statements:
            try:
                cur = c.execute(q)
                out.append(cur.statusmessage)
            except psycopg.Error as e:
                out.append((e.sqlstate, e.diag.message_primary, e.diag.statement_position))
    return out


@pytest.mark.backlog_fixed("RP-1365")
def test_drop_missing_type_error(dsn: str) -> None:
    """A missing type's 42704 had a position and lost a `public.` qualifier."""
    got = answers(
        dsn,
        [
            "drop domain nosuchd",
            "drop domain s1218.nosuchd",
            "drop type nosucht",
            "drop type s1218.nosucht",
            "drop domain public.nosuchd",
            "drop type public.nosucht",
        ],
    )
    assert got == [
        ("42704", 'type "nosuchd" does not exist', None),
        ("42704", 'type "s1218.nosuchd" does not exist', None),
        ("42704", 'type "nosucht" does not exist', None),
        ("42704", 'type "s1218.nosucht" does not exist', None),
        ("42704", 'type "public.nosuchd" does not exist', None),
        ("42704", 'type "public.nosucht" does not exist', None),
    ]
