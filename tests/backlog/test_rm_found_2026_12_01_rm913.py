"""Gaps found while working RM-913 (a SORT_MERGE's duplicate counts)."""

from __future__ import annotations

import uuid
from typing import Any

import pytest


def _shape(stage: dict) -> list:
    """The plan's stages, inputs nested: `[stage, indexName, inputs]`."""
    inputs = stage.get("inputStages") or ([stage["inputStage"]] if "inputStage" in stage else [])
    return [stage["stage"], stage.get("indexName"), [_shape(s) for s in inputs]]


@pytest.mark.backlog("RM-1059")
def test_an_in_branch_of_an_or_is_exploded_for_the_sort(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explodes an `$or`'s `$in` branch into a scan per value
    and merges them with the other branches' in the sort's order (measured
    2026-12-01). This server plans an OR under a blocking SORT."""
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
