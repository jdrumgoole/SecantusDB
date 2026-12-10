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


@pytest.mark.backlog_fixed("RM-1105")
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


@pytest.mark.backlog_fixed("RM-1105")
def test_an_outside_clause_pushed_into_a_multikey_branch_is_rechecked_above_the_or(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 rechecks the outside `t: 3` in a FETCH over the `OR`
    of `{$or: [{c: 5, b: 2}, {t: 4, a: 0}], t: 3}` over `b_1_a_1`, `d_1` and
    a multikey `t_1_a_1`."""
    q = {"$or": [{"c": 5, "b": 2}, {"t": 4, "a": 0}], "t": 3}
    ix = [[("b", 1), ("a", 1)], "d", [("t", 1), ("a", 1)]]
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


@pytest.mark.backlog_fixed("RM-1105")
def test_an_intersection_with_a_multikey_compound_index_is_not_built(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists no `AND_SORTED` of `a_1` and a multikey `b_1_t_1`
    for `{b: 2, a: 0, t: 4}`: the enumerator compounds `t` into the second
    index of a pair only when it is not multikey, so that scan bounds `b`
    alone and is not in `RecordId` order."""
    q = {"b": 2, "a": 0, "t": 4}
    ix = ["a", [("b", 1), ("t", 1)]]
    assert len(_plans(mongod, ix, q)) == 2
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


@pytest.mark.backlog("RM-1106")
def test_an_or_of_two_ranges_of_one_field_beside_a_clause_on_it_keeps_mongods_plan_list(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists an `AND_SORTED` of two `d_1` scans for `{$or: [{d:
    {$gt: 4}}, {d: {$gt: 1}, b: 3}], d: 6}` over `d_1` (the clause beside the
    `$or` is `d: 6`, a point, and the `$or`'s branches read the one index
    twice); this server lists two plans."""
    q = {"$or": [{"d": {"$gt": 4}}, {"d": {"$gt": 1}, "b": 3}], "d": 6}
    assert _plans(rust_mongo, ["d"], q) == _plans(mongod, ["d"], q)
