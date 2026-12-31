"""What a sort is reported as: `serverStatus`'s counters and the profiler's
`hasSortStage`, against mongod 8.2. `$sortByCount` and `$bucket` are a `$group`
and a `$sort` there, a collection that does not exist sorts nothing, and the
stages of a `$lookup`'s pipeline that come to the same for every outer
document run once.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "sort_reporting"
GROUP = {"$group": {"_id": "$x", "n": {"$sum": 1}}}
COUNTS = {"$sortByCount": "$x"}
BUCKET = {"$bucket": {"groupBy": "$x", "boundaries": [0, 1, 9]}}
SET = {"$set": {"z": 1}}


def _lookup(*pipeline: dict, **options: Any) -> list[dict]:
    return [{"$lookup": {"from": "a", "pipeline": list(pipeline), "as": "j", **options}}]


PIPELINES: dict[str, list[dict]] = {
    "$sort": [{"$sort": {"x": 1}}],
    "$group and $sort": [GROUP, {"$sort": {"n": -1}}],
    "$sortByCount": [COUNTS],
    "$sortByCount, matched": [{"$match": {"x": 1}}, COUNTS],
    "$sortByCount and $limit": [COUNTS, {"$limit": 1}],
    "$sortByCount twice": [COUNTS, {"$sortByCount": "$count"}],
    "$bucket": [BUCKET],
    "$facet": [{"$facet": {"a": [COUNTS], "b": [BUCKET]}}],
    "$unionWith": [{"$unionWith": {"coll": "empty", "pipeline": [COUNTS]}}],
    "$lookup": _lookup(COUNTS),
    "$lookup of a $group": _lookup(GROUP, {"$sort": {"n": 1}}),
    "$lookup of a $bucket": _lookup(BUCKET),
    "$lookup, correlated": _lookup(
        {"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}, COUNTS, let={"v": "$x"}
    ),
    "$lookup, random at the start": _lookup(
        {"$match": {"$expr": {"$lt": [{"$rand": {}}, 2]}}}, GROUP, {"$sort": {"_id": 1}}
    ),
    "$lookup, random at the end": _lookup(
        GROUP, {"$sort": {"_id": 1}}, {"$addFields": {"r": {"$rand": {}}}}
    ),
}

COMMANDS: dict[str, dict] = {
    "find": {"find": "?", "sort": {"x": 1}},
    "update": {"update": "?", "updates": [{"q": {}, "u": SET, "sort": {"x": 1}}]},
    "update of two": {
        "update": "?",
        "updates": [{"q": {}, "u": SET, "sort": {"x": 1}}, {"q": {"x": 1}, "u": SET}],
    },
}


def _counters(client: Any) -> list[int]:
    metrics = client.admin.command("serverStatus")["metrics"]
    sort = metrics["query"]["sort"]
    return [
        metrics["operation"]["scanAndOrder"],
        sort["totalKeysSorted"],
        sort["totalBytesSorted"],
    ]


def _ran(client: Any, command: dict) -> tuple[list[int], list[dict]]:
    client.drop_database(DB)
    db = client[DB]
    db.a.insert_many([{"_id": i, "x": i % 3} for i in range(9)])
    db.create_collection("empty")
    db.command("profile", 2)
    try:
        before = _counters(client)
        db.command(command)
        moved = [b - a for a, b in zip(before, _counters(client), strict=True)]
    finally:
        db.command("profile", 0)
    entries = db.system.profile.find({"ns": f"{DB}.{next(iter(command.values()))}"})
    kept = ("op", "hasSortStage", "planSummary")
    return moved, [{k: e[k] for k in kept if k in e} for e in entries]


@pytest.mark.parametrize("coll", ["a", "empty", "missing"])
@pytest.mark.parametrize("name", PIPELINES)
def test_a_pipeline(rust_mongo: Any, mongod_rs: Any, name: str, coll: str) -> None:
    command = {"aggregate": coll, "pipeline": PIPELINES[name], "cursor": {}}
    same(*(_ran(client, command) for client in (rust_mongo, mongod_rs)))


@pytest.mark.parametrize("coll", ["a", "empty", "missing"])
@pytest.mark.parametrize("name", COMMANDS)
def test_a_command(rust_mongo: Any, mongod_rs: Any, name: str, coll: str) -> None:
    command = {k: coll if v == "?" else v for k, v in COMMANDS[name].items()}
    same(*(_ran(client, command) for client in (rust_mongo, mongod_rs)))


def test_a_lookup_draws_again_for_each_document(rust_mongo: Any, mongod_rs: Any) -> None:
    """What a random stage makes is each outer document's own; the stages
    before it are not run again."""
    for client in (rust_mongo, mongod_rs):
        client.drop_database(DB)
        client[DB].a.insert_many([{"_id": i, "x": i % 3} for i in range(9)])
        last = PIPELINES["$lookup, random at the end"]
        drawn = [d["j"][0]["r"] for d in client[DB].a.aggregate(last)]
        assert len(set(drawn)) == 9
