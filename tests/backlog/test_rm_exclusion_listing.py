"""How `explain` lists a `$bucketAuto` and adjacent exclusions, compared with
mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer


def _explained(client: Any, pipelines: list) -> list:
    client.drop_database("rmexl")
    db = client.rmexl
    db.c.insert_many([{"_id": n, "a": n, "b": n, "d": n} for n in range(1, 4)])

    def stages(pipeline: list) -> Any:
        reply = db.command("aggregate", "c", pipeline=pipeline, explain=True)
        listed = reply.get("stages")
        if listed is None:
            plan = reply["queryPlanner"]["winningPlan"]
            return plan.get("queryPlan", plan).get("transformBy")
        return listed[1:]

    return [mongo_answer(lambda p=p: stages(p)) for p in pipelines]


@pytest.mark.backlog_fixed("RM-942")
def test_a_bucket_auto_is_listed_with_its_output(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists a `$bucketAuto`'s `output` (a count by default),
    its constants as `$const` and its fields in its own order; this server
    listed the stage as written."""
    plain = {"groupBy": "$a", "buckets": 2}
    pipelines = [
        [{"$bucketAuto": spec}]
        for spec in (
            plain,
            {**plain, "output": {"s": {"$sum": "$b"}}},
            {**plain, "output": {"s": {"$sum": 1}}},
            {**plain, "granularity": "R5"},
            {"buckets": 2.0, "groupBy": {"$add": ["$a", 1]}, "output": {"n": {"$count": {}}}},
        )
    ]
    theirs = _explained(mongod, pipelines)
    assert all(kind == "ok" for kind, _ in theirs)
    assert _explained(rust_mongo, pipelines) == theirs


@pytest.mark.backlog("RM-941")
def test_adjacent_exclusions_are_merged(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 merges two exclusions in a row into one; this server
    keeps the second as a stage of its own."""
    pipelines = [
        [{"$project": {"b": 0}}, {"$project": {"d": 0}}, {"$unwind": "$a"}],
        [{"$project": {"b": 0}}, {"$unset": "d"}, {"$group": {"_id": "$a"}}],
    ]
    assert _explained(rust_mongo, pipelines) == _explained(mongod, pipelines)
