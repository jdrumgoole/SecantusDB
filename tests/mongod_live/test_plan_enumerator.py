"""The plans mongod's `PlanEnumerator` lists for a contained `$or`, against mongod 8.2.11 (RM-852).

mongod enumerates a branch's choices (one index at a time, then pairs of
indexes for `AND_SORTED`, capped at three pairs), and walks the branches'
choices in lockstep, ten states at most; the access planner then drops the
states it cannot build, which is why the number of plans is not the product.
Each case compares the multiset of plan shapes `explain` lists (the winner
and the rejected plans), which is the enumerator's output as the
multi-planner saw it.
"""

from __future__ import annotations

from typing import Any

import pytest

A, B, C, D = "a", "b", "c", "d"


def _shape(plan: dict) -> str:
    stage = plan["stage"]
    if "indexName" in plan:
        return f"{stage}({plan['indexName']})"
    kids = plan.get("inputStages") or ([plan["inputStage"]] if "inputStage" in plan else [])
    inner = [_shape(k) for k in kids]
    if stage in ("OR", "AND_SORTED"):
        inner.sort()
    return f"{stage}[{','.join(inner)}]"


def _plans(client: Any, indexes: list, query: dict) -> list[str]:
    client.drop_database("plan_enum")
    col = client.plan_enum.c
    col.insert_many(
        [
            {"_id": i, "a": i % 100, "b": (i // 20) % 100, "c": i % 7, "d": i % 11}
            for i in range(2000)
        ]
    )
    for keys in indexes:
        col.create_index(keys)
    got = client.plan_enum.command(
        "explain", {"find": "c", "filter": query}, verbosity="queryPlanner"
    )["queryPlanner"]
    plans = [got["winningPlan"], *got.get("rejectedPlans", [])]
    return sorted(_shape(p) for p in plans)


ac, bc, ca = [("a", 1), ("c", 1)], [("b", 1), ("c", 1)], [("c", 1), ("a", 1)]
ad, bd = [("a", 1), ("d", 1)], [("b", 1), ("d", 1)]

CASES: dict[str, tuple[list, dict]] = {
    # RM-852's own shape: eight plans, the product's tail lost to a branch
    # that cannot take an outside clause on both sides.
    "compound branch with an outside clause": (
        [A, B, ac, bc, ca],
        {"$or": [{"a": 3, "b": 1}, {"b": 5}], "c": {"$lt": 3}},
    ),
    # Eight choices for the first branch (four singles, four pairs): ten
    # states, seven plans, since `AND_SORTED` over a compound scan is not built.
    "intersections take their turn and fail": (
        [A, B, ad, bd],
        {"$or": [{"a": 3, "b": 1}, {"b": 5}], "e": 1},
    ),
    "two compound indexes per branch": (
        [ac, bc],
        {"$or": [{"a": 3, "b": 1}, {"b": 5}], "c": {"$lt": 3}},
    ),
    "single predicates, four and two indexes": (
        [A, [("a", 1), ("b", 1)], [("a", 1), ("c", 1)], ad, B, bc],
        {"$or": [{"a": 3}, {"b": 5}], "e": 1},
    ),
    "single predicates, three by three": (
        [A, ac, ad, B, bc, bd],
        {"$or": [{"a": 3}, {"b": 5}], "e": 1},
    ),
    "limit of ten states": (
        [A, ac, ad, [("a", 1), ("b", 1)], B, bc, bd, [("b", 1), ("a", 1)]],
        {"$or": [{"a": 3}, {"b": 5}], "e": 1},
    ),
}


@pytest.mark.mongod_live
@pytest.mark.parametrize("name", list(CASES))
def test_the_plans_of_a_contained_or_are_mongods(name: str, rust_mongo: Any, mongod: Any) -> None:
    indexes, query = CASES[name]
    assert _plans(rust_mongo, indexes, query) == _plans(mongod, indexes, query)
