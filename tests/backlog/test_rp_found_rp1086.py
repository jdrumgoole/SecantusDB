"""Regression tests of the divergence found while working RP-1086 (a
`record` `INSERT ... SELECT` column written to a non-composite column was
0A000; fixed): RP-1175 (`CREATE CAST` naming a pseudo-type was 42704 `type
"record" does not exist`, not 42809; fixed).

An answer is `(sqlstate, message)` for an error, or the command tag. The
expected answers were measured on PostgreSQL 15.19 (the four first) and
15.20 (the rest); `CreateCast` looks both types up, then refuses a
pseudo-type source, then target, before it looks for the function, so
none of these needs one. The message names the type as `TypeNameToString`
writes it: schema kept, quotes gone, `[]` for an array.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


def answer(rust_pg: object, query: str) -> Any:
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        try:
            cur = c.execute(query)
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary)
        return cur.statusmessage


PSEUDO = {
    "create cast (record as int) with inout": (
        "42809",
        "source data type record is a pseudo-type",
    ),
    "create cast (int as record) with inout": (
        "42809",
        "target data type record is a pseudo-type",
    ),
    "create cast (anyelement as int) with inout": (
        "42809",
        "source data type anyelement is a pseudo-type",
    ),
    "create cast (int as void) with inout": (
        "42809",
        "target data type void is a pseudo-type",
    ),
    # Both lookups come before either pseudo-type check.
    "create cast (record as nosuch) with inout": (
        "42704",
        'type "nosuch" does not exist',
    ),
    "create cast (pg_catalog.record as int) with inout": (
        "42809",
        "source data type pg_catalog.record is a pseudo-type",
    ),
    "create cast (record[] as int) with inout": (
        "42809",
        "source data type record[] is a pseudo-type",
    ),
    'create cast ("any" as int) with inout': (
        "42809",
        "source data type any is a pseudo-type",
    ),
    "create cast (unknown as int) with inout": (
        "42809",
        "source data type unknown is a pseudo-type",
    ),
    "create cast (int as cstring) with inout": (
        "42809",
        "target data type cstring is a pseudo-type",
    ),
    # The pseudo-type check comes before "the same".
    "create cast (record as record) with inout": (
        "42809",
        "source data type record is a pseudo-type",
    ),
}


@pytest.mark.backlog_fixed("RP-1175")
@pytest.mark.parametrize("query", list(PSEUDO))
def test_create_cast_pseudo_type(query: str, rust_pg: object) -> None:
    """A pseudo-type is a type `CREATE CAST` names and refuses; here it was
    not found at all."""
    assert answer(rust_pg, query) == PSEUDO[query]
