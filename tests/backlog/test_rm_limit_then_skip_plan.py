"""The plan of an aggregate whose `$skip` takes every document a `$limit` ahead
of it passes, as mongod 8.2.11 runs it (2026-12-15, found with RM-1101)."""

from __future__ import annotations

from typing import Any

import pytest


def _stages(plan: dict) -> list:
    out = []
    while plan:
        out.append((plan["stage"], plan.get("limitAmount", plan.get("skipAmount"))))
        plan = plan.get("inputStage")
    return out


def _plan(client: Any, pipeline: list) -> tuple[list, int]:
    client.drop_database("limit_skip_plan")
    c = client.limit_skip_plan.c
    c.insert_many([{"_id": i, "x": i} for i in range(40)])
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


@pytest.mark.backlog("RM-10022")
@pytest.mark.parametrize("skip", [5, 7, 50])
def test_a_skip_past_a_limit_explains_as_a_limit_of_0_over_a_skip(
    rust_mongo: Any, mongod: Any, skip: int
) -> None:
    """`[{$limit: 5}, {$skip: n}]` is `LIMIT` 0 over `SKIP` 5 over the scan,
    which examines nothing; this server's query skips more documents than the
    collection holds, and examines all 40 of them."""
    pipeline = [{"$limit": 5}, {"$skip": skip}]
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)
