"""What the plan enumerator port (RM-852) left: plan lists that still differ
from mongod 8.2.11, found by a randomised comparison of `explain`'s plans."""

from __future__ import annotations

from typing import Any

import pytest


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
    client.drop_database("rm1105")
    col = client.rm1105.c
    col.insert_many(
        [{"_id": i, "b": (i // 20) % 100, "c": i % 7, "t": [i % 5, i % 13]} for i in range(1500)]
    )
    for keys in indexes:
        col.create_index(keys)
    got = client.rm1105.command(
        "explain", {"find": "c", "filter": query}, verbosity="queryPlanner"
    )["queryPlanner"]
    return sorted(_shape(p) for p in [got["winningPlan"], *got.get("rejectedPlans", [])])


@pytest.mark.backlog("RM-1105")
def test_an_outside_clause_on_a_branchs_field_keeps_mongods_plan_list(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists three plans for `{$or: [{t: 2, b: {$lt: 4}}, {b:
    1}], b: 3}` over `b_1` and a multikey `t_1`, none an `AND_SORTED` of the
    first branch's two scans; this server lists that one too."""
    q = {"$or": [{"t": 2, "b": {"$lt": 4}}, {"b": 1}], "b": 3}
    ix = ["b", "t"]
    assert len(_plans(mongod, ix, q)) == 3
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)
