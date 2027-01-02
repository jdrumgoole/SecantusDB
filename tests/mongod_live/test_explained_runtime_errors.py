"""An `explain` that runs the pipeline answers what a stage of it fails with;
one that only plans it does not; and what the query itself fails with is in
the document (mongod 8.2.11, 2027-01-02)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import mongo_answer, same

_DB = "explained_errors"
_FAILS = {"$divide": [1, "$z"]}
_SET = {"$set": {"x": _FAILS}}
_KEEP = {"$_internalInhibitOptimization": {}}
_PIPELINES: dict[str, list[Any]] = {
    "densify strings": [{"$densify": {"field": "s", "range": {"step": 1, "bounds": "full"}}}],
    "densify too many": [{"$densify": {"field": "_id", "range": {"step": 1e-6, "bounds": "full"}}}],
    "fill strings": [{"$fill": {"sortBy": {"_id": 1}, "output": {"s": {"method": "linear"}}}}],
    "fill over equals": [{"$fill": {"sortBy": {"a": 1}, "output": {"n": {"method": "linear"}}}}],
    "fill a value": [{"$fill": {"output": {"q": {"value": _FAILS}}}}],
    "window": [{"$setWindowFields": {"partitionBy": "$l", "output": {"q": {"$sum": "$a"}}}}],
    "set": [_SET],
    "set, limited": [_SET, {"$limit": 1}],
    "set of none": [{"$match": {"a": {"$gt": 50}}}, _SET],
    "redact": [{"$redact": "$a"}],
    "bucket": [{"$bucket": {"groupBy": "$a", "boundaries": [0, 1]}}],
    "facet": [{"$facet": {"x": [_SET]}}],
    "lookup": [{"$lookup": {"from": "c", "pipeline": [_SET], "as": "q"}}],
    "union": [{"$unionWith": {"coll": "c", "pipeline": [_SET]}}],
    "project": [{"$project": {"x": _FAILS}}],
    "project, and more": [{"$project": {"x": _FAILS}}, _KEEP],
    "match": [{"$match": {"$expr": _FAILS}}],
    "match, and more": [{"$match": {"$expr": _FAILS}}, _KEEP],
    "group": [{"$group": {"_id": "$a", "x": {"$sum": _FAILS}}}],
}


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod_rs):
        client.drop_database(_DB)
        client[_DB].c.insert_many(
            [
                {"_id": i, "a": i % 3, "s": f"x{i}", "z": 0, "l": [1], "n": 1 if i % 2 else None}
                for i in range(10)
            ]
        )
    return rust_mongo[_DB], mongod_rs[_DB]


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("name", _PIPELINES)
def test_what_an_explain_fails_with(seeded: tuple[Any, Any], name: str, verbosity: str) -> None:
    command = {"aggregate": "c", "pipeline": _PIPELINES[name], "cursor": {}}

    def explained(db: Any) -> Any:
        reply = db.command("explain", command, verbosity=verbosity)
        return reply["ok"]

    ours, theirs = (mongo_answer(lambda db=db: explained(db)) for db in seeded)
    same(ours, theirs)
