"""An ``explain`` writes nothing, whatever its verbosity.

An ``explain`` of a pipeline that ends in ``$out`` or ``$merge`` ran that
stage under ``executionStats`` and ``allPlansExecution``: it created the
target, and replaced one that was there. mongod 8.2.11 runs the stages in
front of it, reports that it returned nothing, and writes nothing.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same

VERBOSITIES = ["queryPlanner", "executionStats", "allPlansExecution"]

WRITING_STAGES: dict[str, dict[str, Any]] = {
    "merge_new": {"$merge": "made"},
    "merge_there": {"$merge": "there"},
    "merge_replace": {"$merge": {"into": "there", "whenMatched": "replace"}},
    "merge_pipeline": {"$merge": {"into": "there", "whenMatched": [{"$set": {"z": 1}}]}},
    "merge_itself": {"$merge": {"into": "src", "whenMatched": "replace"}},
    "merge_other_db": {"$merge": {"into": {"db": "explain_other", "coll": "made"}}},
    "out_new": {"$out": "made"},
    "out_there": {"$out": "there"},
    "out_itself": {"$out": "src"},
    "out_other_db": {"$out": {"db": "explain_other", "coll": "made"}},
}

IN_FRONT: dict[str, list[dict[str, Any]]] = {
    "nothing": [],
    "match": [{"$match": {"x": 1}}],
    "group": [{"$group": {"_id": "$x"}}],
    "window": [{"$setWindowFields": {"sortBy": {"x": 1}, "output": {"n": {"$sum": 1}}}}],
    "limit": [{"$limit": 2}],
    "union": [{"$unionWith": "there"}],
    "replace_root": [{"$replaceRoot": {"newRoot": {"_id": "$_id"}}}],
    "facet": [{"$facet": {"a": [{"$count": "n"}]}}],
}

WRITES: dict[str, dict[str, Any]] = {
    "update_many": {
        "update": "src",
        "updates": [{"q": {}, "u": {"$set": {"z": 1}}, "multi": True}],
    },
    "update_upsert": {
        "update": "made",
        "updates": [{"q": {"_id": 1}, "u": {"n": 1}, "upsert": True}],
    },
    "delete_many": {"delete": "src", "deletes": [{"q": {}, "limit": 0}]},
    "fam_remove": {"findAndModify": "src", "query": {"x": 1}, "remove": True},
    "fam_update": {"findAndModify": "src", "query": {"x": 1}, "update": {"$set": {"q": 1}}},
    "fam_upsert": {
        "findAndModify": "src",
        "query": {"_id": 88},
        "update": {"q": 1},
        "upsert": True,
    },
}


def seed(client: Any) -> None:
    client.drop_database("explain_writes")
    client.drop_database("explain_other")
    db = client.explain_writes
    db.src.insert_many([{"_id": i, "x": i % 3} for i in range(6)])
    db.there.insert_many([{"_id": 0, "old": 1}, {"_id": 9, "old": 2}])


def state(client: Any) -> dict[str, list[Any]]:
    """Every document of both databases."""
    return {
        f"{name}.{coll}": list(client[name][coll].find().sort("_id", 1))
        for name in ("explain_writes", "explain_other")
        for coll in sorted(client[name].list_collection_names())
    }


def explained(client: Any, command: dict[str, Any], verbosity: str) -> list[Any]:
    """What an explain of ``command`` says each stage returned; it must
    leave both databases as they were."""
    before = state(client)
    reply = client.explain_writes.command("explain", command, verbosity=verbosity)
    assert state(client) == before, f"the explain wrote ({verbosity})"
    return [[next(iter(s)), s.get("nReturned")] for s in reply.get("stages", [])]


@pytest.mark.parametrize("front", IN_FRONT)
def test_an_explained_out_or_merge_writes_nothing(rust_mongo: Any, mongod: Any, front: str) -> None:
    seed(rust_mongo)
    seed(mongod)
    for name, stage in WRITING_STAGES.items():
        command = {"aggregate": "src", "pipeline": [*IN_FRONT[front], stage], "cursor": {}}
        for verbosity in VERBOSITIES:
            ours = explained(rust_mongo, command, verbosity)
            same([name, ours], [name, explained(mongod, command, verbosity)])


def test_an_explained_out_behind_a_lookup_writes_nothing(rust_mongo: Any) -> None:
    seed(rust_mongo)
    join = {"$lookup": {"from": "there", "localField": "x", "foreignField": "_id", "as": "l"}}
    for stage in WRITING_STAGES.values():
        command = {"aggregate": "src", "pipeline": [join, stage], "cursor": {}}
        for verbosity in VERBOSITIES:
            assert explained(rust_mongo, command, verbosity)


@pytest.mark.parametrize("name", WRITES)
def test_an_explained_write_writes_nothing(rust_mongo: Any, mongod: Any, name: str) -> None:
    seed(rust_mongo)
    seed(mongod)
    for verbosity in VERBOSITIES:
        ours = explained(rust_mongo, WRITES[name], verbosity)
        same(ours, explained(mongod, WRITES[name], verbosity))
