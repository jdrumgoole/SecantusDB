"""Pipelines over more than is read into memory at once: the documents come
in mongod 8.2's order, equal sort keys among them, and the read counts in the
plan cache and the index statistics as a small one does.
"""

from __future__ import annotations

import random
from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "large_pipeline_counters"
COUNTED = {"n": {"$sum": 1, "window": {"documents": ["unbounded", "current"]}}}
MATCH = {"$match": {"a": {"$gt": 2}, "b": {"$lt": 3}}}
IDS = {"$project": {"b": 1, "n": 1}}

PIPELINES: dict[str, list[dict]] = {
    "a sort": [{"$sort": {"b": 1}}, IDS],
    "a sort of a match": [MATCH, {"$sort": {"b": -1}}, IDS],
    "a sort an index gives": [{"$sort": {"a": 1}}, IDS],
    "a sort and a limit": [MATCH, {"$sort": {"b": 1}}, {"$limit": 20}, IDS],
    "a window": [{"$setWindowFields": {"sortBy": {"b": 1}, "output": COUNTED}}, IDS],
    "a window of a match": [
        MATCH,
        {"$setWindowFields": {"partitionBy": "$b", "sortBy": {"c": 1}, "output": COUNTED}},
        IDS,
    ],
    "a window an index gives": [{"$setWindowFields": {"sortBy": {"a": 1}, "output": COUNTED}}, IDS],
    "a window of a computed partition": [
        {
            "$setWindowFields": {
                "partitionBy": {"$mod": ["$b", 2]},
                "sortBy": {"c": 1},
                "output": COUNTED,
            }
        },
        IDS,
    ],
    "a window, then a sort": [
        {"$setWindowFields": {"sortBy": {"b": 1}, "output": COUNTED}},
        {"$sort": {"c": 1}},
        IDS,
    ],
    "a group": [MATCH, {"$group": {"_id": "$b", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}],
    "a group of no field": [{"$group": {"_id": None, "n": {"$sum": 1}}}],
    "a join": [
        {"$match": {"a": {"$lt": 15}}},
        {"$lookup": {"from": "o", "localField": "a", "foreignField": "a", "as": "x"}},
        {"$project": {"x": 1}},
    ],
    "a join, then a sort": [
        {"$match": {"a": {"$lt": 15}}},
        {
            "$lookup": {
                "from": "o",
                "localField": "a",
                "foreignField": "a",
                "pipeline": [{"$project": {"a": 1}}],
                "as": "x",
            }
        },
        {"$sort": {"c": 1}},
        {"$project": {"x": 1}},
    ],
    "a sort, then a join": [
        {"$match": {"a": {"$lt": 15}}},
        {"$sort": {"c": 1}},
        {
            "$lookup": {
                "from": "o",
                "let": {"a": "$a"},
                "pipeline": [{"$match": {"$expr": {"$eq": ["$a", "$$a"]}}}],
                "as": "x",
            }
        },
        {"$project": {"x": 1}},
    ],
    "a join of a large collection": [
        {"$match": {"_id": {"$lt": 4}}},
        {
            "$lookup": {
                "from": "c",
                "localField": "a",
                "foreignField": "a",
                "pipeline": [{"$sort": {"b": 1}}, {"$project": {"b": 1}}],
                "as": "x",
            }
        },
        {"$project": {"x": 1}},
    ],
    "a join that makes too much to hold": [
        {"$match": {"_id": {"$lt": 2}}},
        {"$lookup": {"from": "c", "pipeline": [{"$sort": {"c": 1}}], "as": "x"}},
        {"$project": {"n": {"$size": "$x"}}},
    ],
    "a join that makes too much of each document": [
        {"$match": {"_id": {"$lt": 3}}},
        {
            "$lookup": {
                "from": "c",
                "let": {"b": "$b"},
                "pipeline": [{"$match": {"$expr": {"$gte": ["$a", "$$b"]}}}, {"$sort": {"c": 1}}],
                "as": "x",
            }
        },
        {"$unwind": "$x"},
        {"$group": {"_id": "$_id", "n": {"$sum": 1}}},
        {"$sort": {"_id": 1}},
    ],
    "a graph of a large collection": [
        {"$match": {"_id": {"$lt": 4}}},
        {
            "$graphLookup": {
                "from": "c",
                "startWith": "$a",
                "connectFromField": "a",
                "connectToField": "a",
                "as": "x",
            }
        },
        {"$project": {"n": {"$size": "$x"}}},
    ],
    "a union of a large collection": [
        {"$match": {"_id": {"$lt": 4}}},
        {"$project": {"b": 1}},
        {"$unionWith": {"coll": "c", "pipeline": [MATCH, {"$project": {"b": 1}}]}},
    ],
    "a merge": [
        {"$project": {"b": 1}},
        {"$merge": {"into": "out", "whenMatched": "replace"}},
    ],
}


@pytest.fixture(scope="module", autouse=True)
def _filled(rust_mongo: Any, mongod: Any) -> None:
    rng = random.Random(7)
    docs = [
        {
            "_id": i,
            "a": rng.randrange(20),
            "b": rng.randrange(4),
            "c": rng.randrange(6),
            "pad": "x" * 30_000,
        }
        for i in range(1000)
    ]
    for client in (rust_mongo, mongod):
        client.drop_database(DB)
        for at in range(0, len(docs), 200):
            client[DB].c.insert_many(docs[at : at + 200])
        client[DB].o.insert_many([{"_id": i, "a": i} for i in range(20)])
        for name in ("c", "o"):
            client[DB][name].create_index("a")


def _counters(client: Any) -> dict:
    metrics = client.admin.command("serverStatus")["metrics"]
    cache = metrics["query"]["planCache"]
    out = {f"{e}.{k}": v for e in ("classic", "sbe") for k, v in cache[e].items()}
    out.update({f"stage {k}": v for k, v in metrics["aggStageCounters"].items()})
    for name in ("c", "o"):
        for stat in client[DB][name].aggregate([{"$indexStats": {}}]):
            out[f"{name}.{stat['name']}"] = stat["accesses"]["ops"]
    return out


def _run(client: Any, pipeline: list[dict]) -> tuple[list, list]:
    db = client[DB]
    for name in ("c", "o"):
        db.command({"planCacheClear": name})
    moved, rows = [], []
    for _ in range(3):
        before = _counters(client)
        rows = list(db.c.aggregate(pipeline, allowDiskUse=True))
        after = _counters(client)
        moved.append({k: int(after[k] - before[k]) for k in sorted(after) if after[k] != before[k]})
    return rows, moved


@pytest.mark.parametrize("name", list(PIPELINES))
def test_a_large_pipeline(rust_mongo: Any, mongod: Any, name: str) -> None:
    ours, theirs = (_run(client, PIPELINES[name]) for client in (rust_mongo, mongod))
    same(ours[0], theirs[0])
    same(ours[1], theirs[1])
