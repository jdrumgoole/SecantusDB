"""count, distinct and the writes on a clustered collection scan the table (RM-816).

The `_id` of a clustered collection is the table's own key, not an index, for
these commands as for a find (`test_clustered_scan_plans.py`). Measured on
mongod 8.2.11 (2026-11-30): the plans, the plans they beat, what each stage
counted, and what the commands themselves answer and change.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_clustered_scan_plans import _counted, _seed, _tree

_RANGE = {"_id": {"$gt": 190}}
_FILTERS: list[dict] = [
    {},
    {"_id": 3},
    {"_id": 999},
    {"_id": {"$in": [4, 2]}},
    _RANGE,
    {"_id": {"$gte": 10, "$lt": 20}},
    {"_id": {"$ne": 3}},
    {"_id": None},
    {"_id": {"$gt": 190}, "z": 1},
    {"$or": [{"_id": {"$gt": 195}}, {"_id": {"$lt": 3}}]},
    {"x": 1},
    # Contested: the scan against an index of `x` or `y`.
    {"_id": {"$gt": 150}, "x": 1},
    {"_id": {"$lt": 10}, "y": 5},
    {"_id": 100, "x": 2},
]
_HINTS: list[Any] = ["ci", {"_id": 1}, {"$natural": -1}, "x_1", "_id_"]
_COLLATION = {"locale": "en"}
_SET = {"$set": {"z": 0}}


def _update(q: dict, multi: bool, **more: Any) -> dict:
    return {"update": "c", "updates": [{"q": q, "u": _SET, "multi": multi, **more}]}


def _delete(q: dict, limit: int, **more: Any) -> dict:
    return {"delete": "c", "deletes": [{"q": q, "limit": limit, **more}]}


def _fam(q: dict, **more: Any) -> dict:
    return {"findAndModify": "c", "query": q, **more}


def _commands() -> list[dict]:
    out: list[dict] = []
    for q in _FILTERS:
        out.append({"count": "c", "query": q})
        out += [{"distinct": "c", "key": k, "query": q} for k in ("_id", "x", "z")]
        out += [_update(q, True), _update(q, False), _delete(q, 0), _delete(q, 1)]
        out += [_fam(q, update=_SET), _fam(q, remove=True)]
    out += [{"distinct": "c", "key": k} for k in ("_id", "x")]
    for hint in _HINTS:
        for q in ({}, {"_id": 3}, _RANGE):
            out.append({"count": "c", "query": q, "hint": hint})
            out.append({"distinct": "c", "key": "x", "query": q, "hint": hint})
            out.append(_update(q, True, hint=hint))
            out.append(_delete(q, 0, hint=hint))
            out.append(_fam(q, update=_SET, hint=hint))
    # A string under a collation is RM-915, a find's gap too.
    for q in ({"_id": 3}, _RANGE):
        out.append({"count": "c", "query": q, "collation": _COLLATION})
        out.append({"distinct": "c", "key": "x", "query": q, "collation": _COLLATION})
        out.append(_update(q, True, collation=_COLLATION))
        out.append(_delete(q, 1, collation=_COLLATION))
    out += [
        {"count": "c", "query": _RANGE, "skip": 2},
        {"count": "c", "query": _RANGE, "limit": 3},
        {"count": "c", "query": _RANGE, "skip": 2, "limit": 3},
        _update({"_id": 3}, False, upsert=True),
        _update({"_id": 999}, False, upsert=True),
        {
            "update": "c",
            "updates": [
                {"q": {"_id": {"$gt": 999}}, "u": {"$setOnInsert": {"_id": 1000}}, "upsert": True}
            ],
        },
        _fam({"_id": 3}, update=_SET, upsert=True),
        _fam({"_id": 3}, update=_SET, fields={"x": 1}),
    ]
    for q in ({}, _RANGE, {"x": 1}):
        for sort in ({"_id": 1}, {"_id": -1}, {"x": 1}):
            out.append(_fam(q, update=_SET, sort=sort))
            out.append(_fam(q, remove=True, sort=sort))
            out.append(_update(q, False, sort=sort))
    return out


def _explained(db: Any, command: dict) -> dict:
    try:
        e = db.command({"explain": command, "verbosity": "executionStats"})
    except Exception as err:  # noqa: BLE001 -- the refusal is the answer
        return {"command": command, "refused": getattr(err, "code", str(err))}
    plan, stats = e["queryPlanner"], e["executionStats"]
    contested = bool(plan["rejectedPlans"])
    if contested and "count" in command:
        # What a contested count reports beside its winner differs on any
        # collection (RM-916).
        return {"command": command, "winningPlan": _tree(plan["winningPlan"])}
    # A count's and a write's stages carry no works on any collection
    # (RM-917), so only a distinct's are compared.
    no_works = contested or "distinct" not in command
    return {
        "command": command,
        "winningPlan": _tree(plan["winningPlan"]),
        "rejected": [_tree(r) for r in plan["rejectedPlans"]],
        "nReturned": stats["nReturned"],
        "totalKeysExamined": stats["totalKeysExamined"],
        "totalDocsExamined": stats["totalDocsExamined"],
        "stages": _counted(stats["executionStages"], no_works),
    }


@pytest.mark.mongod_live
def test_the_other_commands_plan_a_clustered_collection_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    ours, theirs = _seed(rust_mongo), _seed(mongod)
    for command in _commands():
        same(_explained(ours, command), _explained(theirs, command))


def _ran(db: Any, command: dict) -> dict:
    """What `command` answers, and the collection it leaves."""
    try:
        reply = db.command(command)
        answer = {k: reply.get(k) for k in ("n", "nModified", "values", "value", "upserted")}
        answer["writeErrors"] = [w["code"] for w in reply.get("writeErrors", [])]
    except Exception as err:  # noqa: BLE001 -- the refusal is the answer
        answer = {"refused": getattr(err, "code", str(err))}
    return {"command": command, "answer": answer, "left": list(db.c.find())}


@pytest.mark.mongod_live
def test_the_other_commands_answer_on_a_clustered_collection_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    ours, theirs = _seed(rust_mongo), _seed(mongod)
    kept = list(theirs.c.find())
    for command in _commands():
        same(_ran(ours, command), _ran(theirs, command))
        if next(iter(command)) not in ("count", "distinct"):
            for db in (ours, theirs):
                db.c.delete_many({})
                db.c.insert_many(kept)
