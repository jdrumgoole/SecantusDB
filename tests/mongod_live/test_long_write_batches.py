"""A batch of writes costs time in step with its statements, not their square.

Each statement of an `update`, `delete` or `bulkWrite` is listed by
`currentOp` in place of the command, and this server copied the whole
command's listing back after every one: 8,000 updates took 23 s where mongod
8.2.11 took 0.14 s (2026-12-29). Eight times the statements may cost a good
deal more than eight times the CPU time, but not the sixty-four times that
copying makes it.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.mongod_live.server_cost import TICK, cost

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


@pytest.mark.parametrize("run", [_updates, _deletes, _bulk_write])
def test_a_long_batch_costs_in_step_with_its_statements(
    run: Callable[[Any, int], None], rust_mongo: Any, mongod: Any
) -> None:
    for client in (mongod, rust_mongo):
        client.drop_database("long_batches")
        db = client.long_batches
        db.c.insert_many([{"_id": i} for i in range(100)])
        few, many = (cost(client, lambda db=db, n=n: run(db, n)) for n in (_FEW, _MANY))
        assert many.cpu < _AT_MOST * (few.cpu + TICK), f"{_FEW}: {few}, {_MANY}: {many}"
