"""What a count's, an update's and a delete's stages count (RM-917).

Each command's own stage over the plan it reads, with every work counter of
both, and of each plan the trial ran: what `CountStage`, `UpdateStage`,
`UpsertStage`, `DeleteStage` and `BatchedDeleteStage` do with each work of
their input, and the results a `MultiPlanStage` hands them from its trial.
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator
from typing import Any

import pytest

from tests.backlog.opdebug import no_timed_yields_on
from tests.mongod_live.conftest import same

_COUNTERS = (
    "nReturned",
    "works",
    "advanced",
    "needTime",
    "needYield",
    "saveState",
    "restoreState",
    "isEOF",
    "keysExamined",
    "docsExamined",
    "nCounted",
    "nSkipped",
    "nMatched",
    "nWouldModify",
    "nWouldUpsert",
    "nWouldDelete",
)
_SET = {"$set": {"q": 1}}
# `c` has indexes of `x` and `y`, `p` none but `_id_`, `missing` is not there.
_READS: list[tuple[str, dict]] = [
    ("p", {}),
    ("p", {"x": 3}),
    ("p", {"x": 99}),
    ("p", {"_id": 5}),
    ("p", {"_id": 500}),
    ("p", {"$alwaysFalse": 1}),
    ("c", {"x": 3}),
    ("c", {"x": {"$in": [1, 4, 8]}}),
    ("c", {"_id": {"$gte": 5, "$lt": 9}}),
    ("c", {"$or": [{"x": 1}, {"x": 8, "z": None}]}),
    # Contested, with results left over from the trial and with none.
    ("c", {"x": {"$gt": 5}, "y": 2}),
    ("c", {"x": 99, "y": 99}),
    ("c", {"x": 3, "y": {"$gt": 5}, "z": 7}),
    ("missing", {"x": 3}),
]


@pytest.fixture(autouse=True)
def _no_timed_yields(rust_mongo: Any, mongod: Any) -> Iterator[None]:
    """Both servers with their executors' time-based yields off, so the
    stages' `saveState` / `restoreState` are the commands' own."""
    with no_timed_yields_on(rust_mongo, mongod):
        yield


def _commands() -> Iterator[dict]:
    for coll, q in _READS:
        for page in ({}, {"limit": 2}, {"limit": 4}, {"skip": 1, "limit": 2}, {"skip": 100}):
            yield {"count": coll, "query": q, **page}
        for multi in (False, True):
            for upsert in (False, True):
                statement = {"q": q, "u": _SET, "multi": multi, "upsert": upsert}
                yield {"update": coll, "updates": [statement]}
        for limit in (0, 1):
            yield {"delete": coll, "deletes": [{"q": q, "limit": limit}]}
        fam = {"findAndModify": coll, "query": q}
        yield {**fam, "update": _SET, "upsert": True, "new": True}
        yield {**fam, "remove": True}
        if set(q) != {"_id"} or not isinstance(q["_id"], int):  # RM-981
            yield {**fam, "update": _SET, "fields": {"x": 1}}
            yield {**fam, "remove": True, "fields": {"x": 1}}


def _seed(client: Any) -> Any:
    db = client[f"cw_{uuid.uuid4().hex[:12]}"]
    docs = [{"_id": i, "x": i % 10, "y": i % 7} for i in range(40)]
    db.p.insert_many(docs)
    db.c.insert_many(docs)
    db.c.create_index("x")
    db.c.create_index("y")
    return db


def _tree(stage: dict) -> dict:
    out = {"stage": stage["stage"], **{k: stage[k] for k in _COUNTERS if k in stage}}
    below = [stage["inputStage"]] if "inputStage" in stage else stage.get("inputStages", [])
    return {**out, "inputs": [_tree(s) for s in below]}


def _explained(db: Any, command: dict) -> dict:
    reply = db.command({"explain": command, "verbosity": "allPlansExecution"})
    stats = reply["executionStats"]
    return {
        "command": command,
        "totals": [stats[k] for k in ("nReturned", "totalKeysExamined", "totalDocsExamined")],
        "rejected": [p["stage"] for p in reply["queryPlanner"]["rejectedPlans"]],
        "stages": _tree(stats["executionStages"]),
        "tried": [_tree(p["executionStages"]) for p in stats.get("allPlansExecution", [])],
    }


@pytest.mark.mongod_live
def test_a_commands_stages_count_mongods_works(rust_mongo: Any, mongod: Any) -> None:
    ours, theirs = _seed(rust_mongo), _seed(mongod)
    tried = 0
    for command in _commands():
        expected = _explained(theirs, command)
        tried += len(expected["tried"]) > 1
        same(_explained(ours, command), expected)
    assert tried > 10, "no contested plan was compared"


@pytest.mark.mongod_live
def test_an_unbatched_delete_counts_mongods_works(rust_mongo: Any, mongod: Any) -> None:
    """A multi-document delete of a collection with pre-images is a DELETE,
    which yields around each document."""

    def read(client: Any) -> list[dict]:
        db = _seed(client)
        db.command("collMod", "c", changeStreamPreAndPostImages={"enabled": True})
        out = []
        for q in ({"x": 3}, {"x": {"$gt": 5}, "y": 2}, {"$alwaysFalse": 1}):
            out.append(_explained(db, {"delete": "c", "deletes": [{"q": q, "limit": 0}]}))
        return out

    expected = read(mongod)
    assert {e["stages"]["stage"] for e in expected} == {"DELETE"}, expected
    same(read(rust_mongo), expected)


@pytest.mark.mongod_live
def test_a_find_by_id_hack_and_an_empty_one_count_their_works(rust_mongo: Any, mongod: Any) -> None:
    def read(client: Any) -> list[dict]:
        db = _seed(client)
        return [
            _explained(db, {"find": coll, **more})
            for coll, more in (
                ("p", {"filter": {"_id": 5}, "returnKey": True}),
                ("p", {"filter": {"_id": 500}, "returnKey": True}),
                ("p", {"filter": {"$alwaysFalse": 1}}),
                ("missing", {}),
            )
        ]

    same(read(rust_mongo), read(mongod))
