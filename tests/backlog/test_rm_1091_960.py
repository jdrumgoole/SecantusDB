"""Gap tests for RM-1091 (two clustered `_id` bounds) and RM-960 (the wait for
the listener's next poll), each measured against mongod 8.2.11 on 2026-12-09.
"""

from __future__ import annotations

import socket
import statistics
import struct
import time
import uuid
from typing import Any

import bson
import pytest
from bson import Code, Decimal128

_SPEC = {"key": {"_id": 1}, "unique": True, "name": "c"}


def _bounds(client: Any, flt: dict, collation: dict | None = None) -> dict:
    db = client[f"cl_{uuid.uuid4().hex[:12]}"]
    db.create_collection("c", clusteredIndex=_SPEC)
    db.c.insert_many([{"_id": i, "x": i} for i in range(1, 6)])
    cur = db.c.find(flt)
    if collation:
        cur = cur.collation(collation)
    plan = cur.explain()["queryPlanner"]["winningPlan"]
    return {k: repr(plan.get(k)) for k in ("stage", "direction", "minRecord", "maxRecord")}


@pytest.mark.backlog_fixed("RM-1091")
def test_an_id_eq_decimal_nan_under_a_collation_prints_the_brackets_double(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: `{_id: Decimal128('NaN')}` under a collation is a
    CLUSTERED_IXSCAN with `minRecord` the double `nan` and `maxRecord` the
    Decimal128 NaN; this server printed the Decimal128 for both."""
    flt, coll = {"_id": Decimal128("NaN")}, {"locale": "en"}
    expected = _bounds(mongod, flt, coll)
    assert expected["minRecord"] == "nan", expected
    assert _bounds(rust_mongo, flt, coll) == expected


@pytest.mark.backlog_fixed("RM-1091")
@pytest.mark.parametrize("op", ["$gt", "$gte", "$lt", "$lte"])
def test_an_id_against_code_with_scope_is_a_bounded_clustered_scan(
    rust_mongo: Any, mongod: Any, op: str
) -> None:
    """mongod 8.2.11 bounds `{_id: {op: Code('', {})}}` from `Code('', {})` to
    MaxKey (`$gt`, `$gte`) or to itself (`$lt`, `$lte`); this server had no
    bracket for code with scope and scanned the collection."""
    flt = {"_id": {op: Code("", {})}}
    expected = _bounds(mongod, flt)
    assert expected["stage"] == "'CLUSTERED_IXSCAN'", expected
    assert _bounds(rust_mongo, flt) == expected


def _first_hello_ms(address: tuple[str, int], count: int = 30) -> float:
    # The IPv4 address both servers listen on, not the name they advertise:
    # started without --bind_ip, each names itself `localhost` (as mongod
    # 8.2.11's someHostAndPortForMe does) and binds only 127.0.0.1. Windows
    # resolves `localhost` to ::1 first and spends about 2 s on that refused
    # attempt before it tries 127.0.0.1 -- 2028 ms for mongod 8.2.11 itself,
    # measured 2026-12-11 -- which would time name resolution, not accept.
    address = (socket.gethostbyname(address[0]), address[1])
    body = bson.encode({"hello": 1, "$db": "admin"})
    msg = struct.pack("<I", 0) + b"\x00" + body
    packet = struct.pack("<iiii", 16 + len(msg), 1, 0, 2013) + msg
    times = []
    for _ in range(count):
        t0 = time.perf_counter()
        with socket.create_connection(address) as s:
            s.sendall(packet)
            s.recv(4096)
        times.append((time.perf_counter() - t0) * 1000)
    return statistics.median(times)


@pytest.mark.backlog_fixed("RM-960")
def test_a_new_connection_is_accepted_without_waiting_for_a_poll(
    rust_mongo: Any, mongod: Any
) -> None:
    """Connect then `hello`, median of 30: mongod 8.2.11 answers in about
    0.3 ms; the accept loop slept 5 ms (6.7 ms on macOS) between polls, so
    this server's median was the poll, 7.4 ms. It now waits in `poll`. The budget is the larger of
    2.5 ms and ten times mongod's own median, well under the poll."""
    theirs = _first_hello_ms(mongod.address)
    ours = _first_hello_ms(rust_mongo.address)
    assert ours < max(2.5, 10 * theirs), (ours, theirs)
