"""A batch of writes costs time in step with its statements, not their square.

Each statement of an `update`, `delete` or `bulkWrite` is listed by
`currentOp` in place of the command, and this server copied the whole
command's listing back after every one: 8,000 updates took 23 s where mongod
8.2.11 took 0.14 s (2026-12-29). Eight times the statements may take a good
deal more than eight times as long on a busy machine, but not the sixty-four
times that copying makes it.
"""

from __future__ import annotations

import time
from collections.abc import Callable
from typing import Any

import pytest

_FEW, _MANY = 1000, 8000
_AT_MOST = 24


def _updates(db: Any, n: int) -> None:
    updates = [{"q": {"_id": i % 100}, "u": {"$set": {"x": i}}} for i in range(n)]
    assert db.command("update", "c", updates=updates, ordered=False)["n"] == n


def _deletes(db: Any, n: int) -> None:
    deletes = [{"q": {"_id": -1 - i}, "limit": 1} for i in range(n)]
    assert db.command("delete", "c", deletes=deletes, ordered=False)["n"] == 0


def _bulk_write(db: Any, n: int) -> None:
    ops = [
        {"update": 0, "filter": {"_id": i % 100}, "updateMods": {"$set": {"x": -i}}}
        for i in range(n)
    ]
    reply = db.client.admin.command(
        "bulkWrite", 1, ops=ops, nsInfo=[{"ns": f"{db.name}.c"}], errorsOnly=True
    )
    assert reply["nMatched"] == n


def _fastest(run: Callable[[Any, int], None], db: Any, n: int) -> float:
    took = []
    for _ in range(3):
        start = time.perf_counter()
        run(db, n)
        took.append(time.perf_counter() - start)
    return min(took)


@pytest.mark.parametrize("run", [_updates, _deletes, _bulk_write])
def test_a_long_batch_costs_in_step_with_its_statements(
    run: Callable[[Any, int], None], rust_mongo: Any, mongod: Any
) -> None:
    for client in (mongod, rust_mongo):
        client.drop_database("long_batches")
        db = client.long_batches
        db.c.insert_many([{"_id": i} for i in range(100)])
        few, many = _fastest(run, db, _FEW), _fastest(run, db, _MANY)
        assert many < _AT_MOST * few, f"{_FEW}: {few:.3f} s, {_MANY}: {many:.3f} s"
