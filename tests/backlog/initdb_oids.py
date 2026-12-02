"""Recorded oids of `initdb` objects, read at the numbering of the server a
test runs (RP-1546).

PostgreSQL's `initdb` numbers its objects from one counter: after
`ucs_basic` (12340) the host's libc locales, then its ICU's collations, then
the snowball dictionaries, `information_schema` and `plpgsql`. So every oid
from 12341 up is the host's. The literals in these tests were measured on
the reference cluster (macOS, 372 libc imports, 907 ICU collations:
`und-x-icu` 12713, `information_schema` 13679). Written as `InitdbOid(13679)`
in an expected answer, such a literal is resolved against the server under
test, from where its ICU collations start and how many there are, as the
server numbered them. That checks the server applies its own numbering
consistently; that the numbering is the host's is checked against a live
PostgreSQL on the same host (`test_rp_catalog_reads.py`'s RP-1546 tests).
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Any

import psycopg

REFERENCE_FIRST_ICU = 12713
REFERENCE_ICU_COUNT = 907
REFERENCE_AFTER_ICU = REFERENCE_FIRST_ICU + REFERENCE_ICU_COUNT


@dataclass(frozen=True)
class InitdbOid:
    """A reference cluster's oid in an expected answer; `text` when the
    answer holds it as a string."""

    reference: int
    text: bool = True


def numbering(dsn: str) -> tuple[int, int]:
    """`(und-x-icu's oid, how many built-in ICU collations)` on the server."""
    with psycopg.connect(dsn, autocommit=True) as conn:
        first, count = conn.execute(
            "select min(oid)::int8, count(*) from pg_collation"
            " where collprovider = 'i' and oid < 16384"
        ).fetchone()
    return int(first), int(count)


def host_oid(reference: int, first_icu: int, icu_count: int) -> int:
    """The oid of the reference's object `reference` on a server whose ICU
    collations start at `first_icu`. An ICU collation's is only `und-x-icu`'s
    (the others need the host's list)."""
    if reference < 12341 or reference >= 16384:
        return reference
    if reference == REFERENCE_FIRST_ICU:
        return first_icu
    if reference < REFERENCE_AFTER_ICU:
        raise ValueError(f"{reference}: an ICU collation other than und-x-icu")
    return reference + (first_icu + icu_count - REFERENCE_AFTER_ICU)


def resolve(expected: Any, dsn: str) -> Any:
    """`expected` with each `InitdbOid` replaced by the server's oid."""
    state: dict[str, tuple[int, int]] = {}

    def walk(v: Any) -> Any:
        if isinstance(v, InitdbOid):
            if "n" not in state:
                state["n"] = numbering(dsn)
            oid = host_oid(v.reference, *state["n"])
            return str(oid) if v.text else oid
        if isinstance(v, list):
            return [walk(x) for x in v]
        if isinstance(v, tuple):
            return tuple(walk(x) for x in v)
        if isinstance(v, dict):
            return {k: walk(x) for k, x in v.items()}
        return v

    return walk(expected)


def resolve_sql(statements: list[str], dsn: str) -> list[str]:
    """`statements` with each `{initdb:N}` replaced by the server's oid for
    the reference's `N`."""
    pattern = re.compile(r"\{initdb:(\d+)\}")
    if not any(pattern.search(s) for s in statements):
        return statements
    n = numbering(dsn)
    return [pattern.sub(lambda m: str(host_oid(int(m.group(1)), *n)), s) for s in statements]
