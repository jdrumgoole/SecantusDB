"""A `find` with a limit under `queryFramework: "sbe"`, against a live mongod
8.2 (RM-355).

A slot-based cursor's executor is saved and restored around each `getMore`
with its yield tracker, which counts on where it stopped, and its `LIMIT` is
at its end only for the call that finds it so: a batch the limit fills
exactly leaves the cursor open (the client's `killCursors` follows), and
that call pings nothing (`LimitSkipStage::getNext` does not call its input
once the limit is reached). A classic `find` has the executor's tracker start
again with each `getMore`, and closes the cursor at the result that reaches
the limit. Each test runs the same reads on both servers and compares each
operation's `numYields` and `nreturned`.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest

from tests.backlog.opdebug import logged

from .conftest import same

_PARAMETER = "internalQueryExecYieldIterations"
_PERIOD = "internalQueryExecYieldPeriodMS"
_NEVER = 86_400_000
_DB = "yieldsbefind"


@pytest.fixture
def servers(rust_mongo: Any, mongod_rs: Any) -> Iterator[dict[str, Any]]:
    """Both servers, the two parameters put back afterwards."""
    both = {"rust": rust_mongo, "mongod": mongod_rs}
    was = {
        name: c.admin.command("setParameter", 1, **{_PERIOD: _NEVER})["was"]
        for name, c in both.items()
    }
    # A server's first retryable write reads its session's history: each
    # has run one before the operations compared.
    for c in both.values():
        c.yieldwarm.c.update_one({}, {"$set": {"z": 1}}, upsert=True)
        c.yieldwarm.c.delete_one({})
        c.drop_database("yieldwarm")
    yield both
    for name, c in both.items():
        c.admin.command("setParameter", 1, **{_PARAMETER: -1, _PERIOD: was[name]})


def _lines(
    client: Any, is_mongod: bool, n: int, iterations: int, limit: int, batch: int, sbe: bool
) -> list:
    """Each operation's line: `(command, numYields, nreturned)`, then the
    profile entries' yields."""
    client.admin.command("setParameter", 1, **{_PARAMETER: iterations})
    query = {"find": "c", "filter": {"x": {"$gte": 0}}, "limit": limit, "$db": _DB}
    if sbe:
        client.admin.command({"setQuerySettings": query, "settings": {"queryFramework": "sbe"}})

    def seed(db: Any) -> None:
        db.c.drop()
        db.c.insert_many([{"_id": i, "x": i} for i in range(n)])

    def op(db: Any) -> None:
        list(db.c.find({"x": {"$gte": 0}}, limit=limit, batch_size=batch))

    try:
        lines, entries = logged(client, is_mongod, seed, op, name=_DB)
    finally:
        if sbe:
            client.admin.command({"removeQuerySettings": query})
    return [
        (
            next(iter(a.get("command") or {}), None),
            a.get("numYields"),
            a.get("nreturned"),
            a.get("queryFramework"),
        )
        for _, a in lines
    ] + [e.get("numYield") for e in entries]


#: `(documents, limit, batch size)`: the limit reached inside a batch, at
#: the end of one, past the end of the documents, and in a batch of its own.
_SHAPES = [
    (10, 5, 2),
    (10, 6, 3),
    (10, 4, 2),
    (10, 10, 3),
    (10, 12, 4),
    (10, 3, 5),
    (10, 5, 5),
    (10, 5, 1),
    (9, 9, 3),
    (6, 6, 3),
]


@pytest.mark.parametrize("iterations", [-1, 1, 2, 3, 5])
@pytest.mark.parametrize(("n", "limit", "batch"), _SHAPES, ids=str)
def test_an_sbe_find_with_a_limit_pings_and_closes_as_the_slot_based_cursor_does(
    servers: dict[str, Any], iterations: int, n: int, limit: int, batch: int
) -> None:
    """The yields of each batch go on from the batch before (batches of two at
    three iterations yield 0, 1, 0), the limit's end is found by no work of
    its own, and the cursor a batch of exactly the limit leaves open is
    killed by the client (measured 8.2.11, 2026-12-16)."""
    got = {
        "rust": _lines(servers["rust"], False, n, iterations, limit, batch, True),
        "mongod": _lines(servers["mongod"], True, n, iterations, limit, batch, True),
    }
    same(got["rust"], got["mongod"])
