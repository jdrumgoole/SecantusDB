"""A `$group` an index can answer by itself, under a `hint` and beside a
sparse index: the rows, the plan and the index each read uses, on this server
and on mongod 8.2.
"""

from __future__ import annotations

import re
from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "grouped_hints"
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f-]{27}")
GROUPS = {
    "keys": {"_id": "$b"},
    "first": {"_id": "$b", "m": {"$first": "$a"}},
    "last": {"_id": "$b", "m": {"$last": "$a"}},
    "count": {"_id": "$b", "n": {"$sum": 1}},
}
FRONTS: dict[str, list] = {
    "all": [],
    "match": [{"$match": {"b": {"$gt": 0}}}],
    "other": [{"$match": {"a": {"$gt": 3}, "b": {"$gt": 0}}}],
    "sorted": [{"$sort": {"b": 1, "a": 1}}],
    "backward": [{"$sort": {"b": -1}}],
}
HINTS = [None, "a_1", "b_1", "b_1_a_1", "sp", {"b": 1}, {"$natural": 1}, {"$natural": -1}, "_id_"]


@pytest.fixture(scope="module", autouse=True)
def _filled(rust_mongo: Any, mongod: Any) -> None:
    for client in (rust_mongo, mongod):
        client.drop_database(DB)
        db = client[DB]
        docs = [{"_id": i, "a": (i * 7) % 30, "b": (i * 5) % 4} for i in range(30)]
        db.c.insert_many(docs)
        for keys in ("a", "b", [("b", 1), ("a", 1)]):
            db.c.create_index(keys)
        db.c.create_index([("b", -1)], sparse=True, name="sp")
        db.s.insert_many([{"_id": 0, "b": 0}, {"_id": 1, "b": 1}, {"_id": 2}, {"_id": 3, "b": 1}])
        db.s.create_index("b", sparse=True)


def _stages(node: Any, out: list) -> list:
    if isinstance(node, dict):
        if isinstance(node.get("stage"), str):
            out.append((node["stage"], node.get("indexName"), node.get("direction")))
        for key, value in node.items():
            if key not in ("rejectedPlans", "command"):
                _stages(value, out)
    elif isinstance(node, list):
        for value in node:
            _stages(value, out)
    return out


def _slots(node: Any) -> Any:
    if isinstance(node, dict):
        if "slotBasedPlan" in node:
            return UUID.sub("UUID", str(node["slotBasedPlan"]))
        return next((s for v in node.values() if (s := _slots(v))), None)
    if isinstance(node, list):
        return next((s for v in node if (s := _slots(v))), None)
    return None


def _uses(db: Any) -> dict:
    return {i["name"]: i["accesses"]["ops"] for i in db.c.aggregate([{"$indexStats": {}}])}


def _run(client: Any, pipeline: list, hint: Any) -> dict:
    db = client[DB]
    command: dict = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    if hint is not None:
        command["hint"] = hint
    before = _uses(db)
    rows = db.command(command)["cursor"]["firstBatch"]
    after = _uses(db)
    plan = db.command({"explain": command, "verbosity": "queryPlanner"})
    stages = _stages(plan, [])
    # Groups hashed come in no order mongod keeps from one run to the next.
    if not any(name == "DISTINCT_SCAN" for name, *_ in stages):
        rows = sorted(rows, key=str)
    return {
        "rows": rows,
        "stages": [list(s) for s in stages],
        "slots": _slots(plan),
        "uses": {k: int(after[k] - before[k]) for k in after if after[k] != before[k]},
    }


@pytest.mark.parametrize("hint", HINTS, ids=str)
@pytest.mark.parametrize("front", list(FRONTS))
@pytest.mark.parametrize("group", list(GROUPS))
def test_a_group_reads_what_its_hint_names(
    rust_mongo: Any, mongod: Any, group: str, front: str, hint: Any
) -> None:
    pipeline = [*FRONTS[front], {"$group": GROUPS[group]}]
    same(_run(rust_mongo, pipeline, hint), _run(mongod, pipeline, hint))


@pytest.mark.parametrize("hint", [None, "b_1"])
@pytest.mark.parametrize("front", [[], [{"$sort": {"b": 1}}], [{"$match": {"b": {"$gte": 0}}}]])
def test_a_sparse_index_does_not_drop_the_null_group(
    rust_mongo: Any, mongod: Any, front: list, hint: Any
) -> None:
    """A document without the field has no key in a sparse index, so only a
    hint of it, or a query it answers, leaves its group out."""

    def groups(client: Any) -> list:
        found = client[DB].s.aggregate(
            [*front, {"$group": {"_id": "$b"}}], **({"hint": hint} if hint else {})
        )
        return sorted((g["_id"] for g in found), key=str)

    ours = groups(rust_mongo)
    same(ours, groups(mongod))
    assert (None in ours) == (hint is None and "$match" not in str(front))
