"""`explain` and result of a `$count` whose keys alone decide it over a
compound, multikey or dotted index (RM-1018).

mongod 8.2.11 runs each in SBE as a `GROUP` over a `COUNT_SCAN` (one
interval) or a bare `IXSCAN` (several points), with no `FETCH`; over a
multikey index the slot program makes the record ids unique
(`unique_roaring`), so a document with a key twice is counted once. The
whole reply is compared, slot program text included, with each server's
collection UUID replaced by a placeholder; timings are not.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import no_timed_yields
from tests.mongod_live.conftest import same
from tests.mongod_live.test_sbe_fetch_explain import _uuid
from tests.mongod_live.test_sbe_group_explain import strip

DB = "live_sbe_count_keys"

DOCS = [{"b": i % 3, "z": i, "m": [i, i + 1], "p": {"q": i % 4}} for i in range(30)] + [
    {"b": 1, "m": [3, 3, 5]},
    {"b": 2, "m": [], "p": {}},
]

COUNT = {"$count": "n"}

PIPELINES = [
    [{"$match": {"b": 1}}, COUNT],
    [{"$match": {"b": {"$in": [1, 2]}}}, COUNT],
    [{"$match": {"m": 3}}, COUNT],
    [{"$match": {"m": {"$in": [3, 5]}}}, COUNT],
    [{"$match": {"p.q": 3}}, COUNT],
    [{"$match": {"p.q": {"$in": [1, 3]}}}, COUNT],
]


def _setup(client: Any) -> Any:
    db = client[DB]
    if "c" not in db.list_collection_names():
        db.c.insert_many([dict(d) for d in DOCS])
        db.c.create_index([("b", -1), ("z", 1)])
        db.c.create_index("m")
        db.c.create_index("p.q")
    return db


def _explain(client: Any, cmd: dict, verbosity: str) -> Any:
    db = _setup(client)
    with no_timed_yields(client):
        db.command("explain", cmd, verbosity=verbosity)
        reply = db.command("explain", cmd, verbosity=verbosity)
    return strip(reply, _uuid(db, "c"))


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("pipeline", PIPELINES, ids=[str(p) for p in PIPELINES])
def test_count_from_keys_explain_matches_mongod(
    rust_mongo: Any, mongod: Any, pipeline: list, verbosity: str
) -> None:
    cmd = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    same(_explain(rust_mongo, cmd, verbosity), _explain(mongod, cmd, verbosity))


@pytest.mark.parametrize("pipeline", PIPELINES, ids=[str(p) for p in PIPELINES])
def test_count_from_keys_matches_mongod(rust_mongo: Any, mongod: Any, pipeline: list) -> None:
    def run(client: Any) -> Any:
        return list(_setup(client).c.aggregate(pipeline))

    assert run(rust_mongo) == run(mongod)
