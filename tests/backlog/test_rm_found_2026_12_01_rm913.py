"""Gaps found while working RM-913 (a SORT_MERGE's duplicate counts)."""

from __future__ import annotations

import uuid
from typing import Any

import pytest


def _shape(stage: dict) -> list:
    """The plan's stages, inputs nested: `[stage, indexName, inputs]`."""
    inputs = stage.get("inputStages") or ([stage["inputStage"]] if "inputStage" in stage else [])
    return [stage["stage"], stage.get("indexName"), [_shape(s) for s in inputs]]


@pytest.mark.backlog_fixed("RM-1059")
def test_an_in_branch_of_an_or_is_exploded_for_the_sort(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explodes an `$or`'s `$in` branch into a scan per value
    and merges them with the other branches' in the sort's order (measured
    2026-12-01). This server planned an OR under a blocking SORT."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[f"or_in_{uuid.uuid4().hex[:8]}"]
        try:
            db.g.create_index([("a", 1), ("b", 1)])
            db.g.create_index([("c", 1), ("b", 1)])
            db.g.insert_many([{"_id": i, "a": i % 4, "b": i % 5, "c": i % 3} for i in range(60)])
            find = {
                "find": "g",
                "filter": {"$or": [{"a": {"$in": [1, 2]}}, {"c": 1}]},
                "sort": {"b": 1},
            }
            plan = db.command("explain", find, verbosity="queryPlanner")
            winner = plan["queryPlanner"]["winningPlan"]
            answers.append(_shape(winner.get("queryPlan", winner)))
        finally:
            client.drop_database(db.name)
    ours, theirs = answers
    assert "SORT_MERGE" in str(theirs)
    assert ours == theirs


@pytest.mark.backlog_fixed("RM-1059")
@pytest.mark.parametrize(
    ("filter_", "sort"),
    [
        ({"$or": [{"a": {"$in": [1, 2]}}, {"c": 1}]}, {"b": -1}),
        ({"$or": [{"a": {"$in": [2, 1]}, "d": 3}, {"c": 1}]}, {"b": 1}),
        ({"$or": [{"c": 1}, {"a": {"$in": [1, 2]}}]}, {"b": 1}),
        ({"$or": [{"a": {"$in": [1, 2]}}, {"c": {"$in": [0, 1]}}]}, {"b": 1}),
        ({"$or": [{"a": {"$in": list(range(199))}}, {"c": 1}]}, {"b": 1}),
        ({"$or": [{"a": {"$in": list(range(200))}}, {"c": 1}]}, {"b": 1}),
        ({"$or": [{"a": {"$in": list(range(150))}}, {"c": {"$in": list(range(60))}}]}, {"b": 1}),
    ],
)
def test_an_or_branch_explodes_as_mongod_does(
    rust_mongo: Any, mongod: Any, filter_: dict, sort: dict
) -> None:
    """Measured 8.2.11 (2026-12-06): a backward sort walks each point's scan
    backward, greatest first; a branch's FETCH is copied over each of its
    scans; and every branch's scans count against the cap of 200 together
    (199 points and an equality merge, 200 and an equality sort). The
    documents come back in mongod's order too."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[f"or_in_{uuid.uuid4().hex[:8]}"]
        try:
            db.g.create_index([("a", 1), ("b", 1)])
            db.g.create_index([("c", 1), ("b", 1)])
            db.g.insert_many(
                [{"_id": i, "a": i % 4, "b": i % 5, "c": i % 3, "d": i % 2} for i in range(60)]
            )
            plan = db.command(
                "explain", {"find": "g", "filter": filter_, "sort": sort}, verbosity="queryPlanner"
            )
            winner = plan["queryPlanner"]["winningPlan"]
            winner = winner.get("queryPlan", winner)
            answers.append((_full(winner), [d["_id"] for d in db.g.find(filter_).sort(sort)]))
        finally:
            client.drop_database(db.name)
    ours, theirs = answers
    assert ours == theirs


def _full(stage: dict) -> dict:
    """A stage's name, index, direction, bounds and filter, inputs nested."""
    inputs = stage.get("inputStages") or ([stage["inputStage"]] if "inputStage" in stage else [])
    out = {
        k: stage[k]
        for k in ("stage", "indexName", "direction", "indexBounds", "filter")
        if k in stage
    }
    out["inputs"] = [_full(s) for s in inputs]
    return out
