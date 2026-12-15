"""The plan of an aggregate whose `$skip` takes every document a `$limit` ahead
of it passes, as mongod 8.2.11 runs it (2026-12-15, found with RM-1101)."""

from __future__ import annotations

from typing import Any

import pytest


def _stages(plan: dict) -> list:
    out = []
    # A plan the slot-based engine runs wraps the classic one.
    plan = plan.get("queryPlan", plan)
    while plan:
        out.append((plan["stage"], plan.get("limitAmount", plan.get("skipAmount"))))
        plan = plan.get("inputStage")
    return out


def _plan(client: Any, pipeline: list) -> tuple[list, int]:
    client.drop_database("limit_skip_plan")
    c = client.limit_skip_plan.c
    c.insert_many([{"_id": i, "x": i, "y": i % 7} for i in range(40)])
    c.create_index("y")
    e = c.database.command(
        "explain",
        {"aggregate": c.name, "pipeline": pipeline, "cursor": {}},
        verbosity="executionStats",
    )
    cursor = e["stages"][0]["$cursor"] if "stages" in e else e
    return (
        _stages(cursor["queryPlanner"]["winningPlan"]),
        cursor["executionStats"]["totalDocsExamined"],
    )


@pytest.mark.backlog_fixed("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$limit": 5}, {"$skip": 5}],
        [{"$limit": 5}, {"$skip": 7}],
        [{"$limit": 5}, {"$skip": 50}],
        [{"$limit": 5}, {"$skip": 3}],
        [{"$limit": 5}, {"$skip": 2}, {"$skip": 4}],
        [{"$limit": 5}, {"$skip": 9}, {"$limit": 3}],
        [{"$skip": 2}, {"$limit": 5}, {"$skip": 5}],
        [{"$limit": 5}, {"$skip": 2}, {"$limit": 2}, {"$skip": 2}],
        [{"$match": {"y": 3}}, {"$limit": 2}, {"$skip": 9}],
        [{"$sort": {"y": 1}}, {"$limit": 2}, {"$skip": 9}],
        [{"$sort": {"x": -1}}, {"$limit": 5}, {"$skip": 9}],
        [{"$limit": 5}, {"$skip": 9}, {"$sort": {"x": 1}}],
        [{"$limit": 5}, {"$skip": 9}, {"$match": {"y": 1}}],
        [{"$project": {"x": 1}}, {"$limit": 5}, {"$skip": 9}],
    ],
)
def test_a_skip_past_a_limit_explains_as_a_limit_of_0_over_a_skip(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """`[{$limit: 5}, {$skip: n}]` is `LIMIT` 0 over `SKIP` of the smaller of
    the two over the scan, which examines nothing (a `$sort` ahead keeps its
    `SORT` and loses the `LIMIT`, and reads every document); this server
    skipped more documents than the collection holds, and examined all 40."""
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)


@pytest.mark.backlog("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$limit": 5}, {"$skip": 9}, {"$group": {"_id": "$x"}}],
        [{"$limit": 5}, {"$skip": 9}, {"$count": "n"}],
    ],
)
def test_a_skip_past_a_limit_in_front_of_a_group_explains_as_a_limit_of_0_over_a_skip(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """The same in front of a stage mongod's slot-based engine takes: its
    plan is `LIMIT` 0 over `SKIP` 5 over the scan, which examines the 5
    documents the limit lets through; this server prints a `SKIP` of
    2305843009213693951 and examines all 40."""
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)
