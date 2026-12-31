"""`serverStatus.metrics.query.planCache`: what each operation finds in the
plan cache, how many shapes it holds and what becomes of its entries, moved by
the same operations on this server and on mongod 8.2.

Left out: an index build, whose own reads mongod counts as skipped, and
`mapReduce`, whose JavaScript this server does not run.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "plan_cache"
TWO = {"a": {"$gt": 5}, "b": 1}
FEW = {"$match": {"_id": {"$lt": 5}}}
GROUP = {"$group": {"_id": "$b"}}
WINDOW = {"$setWindowFields": {"sortBy": {"a": 1}, "output": {"n": {"$sum": 1}}}}


def _lookup(**spec: Any) -> dict:
    return {"$lookup": {"from": "o", "as": "x", **spec}}


JOIN = _lookup(localField="a", foreignField="a")


def _find(query: dict, **options: Any) -> Callable[[Any], Any]:
    return lambda db: db.command({"find": "c", "filter": query, **options})


def _agg(*stages: dict, **options: Any) -> Callable[[Any], Any]:
    command = {"aggregate": "c", "pipeline": list(stages), "cursor": {}, **options}
    return lambda db: db.command(command)


def _explain(command: dict) -> Callable[[Any], Any]:
    return lambda db: db.command({"explain": command, "verbosity": "queryPlanner"})


OPERATIONS: dict[str, Callable[[Any], Any]] = {
    "contested": _find(TWO),
    "contested, sorted": _find(TWO, sort={"a": 1}),
    "one index": _find({"a": 7}),
    "one document by an index": _find({"a": 7}, limit=1, singleBatch=True),
    "no index": _find({"q": 7}),
    "everything": _find({}),
    "everything, sorted": _find({}, sort={"q": 1}),
    "by _id": _find({"_id": 7}),
    "by _id and more": _find({"_id": 7, "a": 7}),
    "hinted": _find(TWO, hint="a_1"),
    "natural": _find(TWO, hint={"$natural": 1}),
    "an OR": _find({"$or": [{"a": 1}, {"b": 2}]}),
    "nothing": _find({"$alwaysFalse": 1}),
    "a missing collection": lambda db: db.command({"find": "zz", "filter": TWO}),
    "count": lambda db: db.command({"count": "c", "query": TWO}),
    "count everything": lambda db: db.command({"count": "c"}),
    "distinct": lambda db: db.command({"distinct": "c", "key": "a", "query": TWO}),
    "distinct of an index": lambda db: db.command({"distinct": "c", "key": "a"}),
    "update": lambda db: db.c.update_one(TWO, {"$set": {"z": 1}}),
    "update by _id": lambda db: db.c.update_one({"_id": 3}, {"$set": {"z": 3}}),
    "delete by an index": lambda db: db.c.delete_many({"a": 999}),
    "findAndModify": lambda db: db.c.find_one_and_update(TWO, {"$set": {"z": 9}}),
    "aggregate": _agg({"$match": TWO}),
    "aggregate everything": _agg(),
    "group": _agg(GROUP),
    "group a match": _agg({"$match": TWO}, GROUP),
    "group hinted": _agg(GROUP, hint="b_1"),
    "window": _agg({"$match": TWO}, WINDOW),
    "facet": _agg({"$match": TWO}, {"$facet": {"x": [{"$match": {"a": 1}}]}}),
    "lookup": _agg(FEW, JOIN),
    "lookup for one": _agg({"$match": {"_id": 5}}, JOIN),
    "lookup of an array": _agg({"$match": {"_id": 5}}, _lookup(localField="g", foreignField="a")),
    "lookup by _id": _agg(FEW, _lookup(localField="a", foreignField="_id")),
    "lookup, then group": _agg(FEW, JOIN, GROUP),
    "lookup, then sort": _agg(FEW, JOIN, {"$sort": {"b": 1}}),
    "lookup of a pipeline": _agg(FEW, _lookup(pipeline=[{"$match": {"a": 1}}])),
    "graphLookup": _agg(
        FEW,
        {
            "$graphLookup": {
                "from": "o",
                "startWith": "$a",
                "connectFromField": "a",
                "connectToField": "a",
                "as": "x",
            }
        },
    ),
    "unionWith": _agg(
        {"$match": TWO}, {"$unionWith": {"coll": "o", "pipeline": [{"$match": {"a": 1}}]}}
    ),
    "sample": _agg({"$sample": {"size": 3}}),
    "indexStats": _agg({"$indexStats": {}}),
    "explain": _explain({"find": "c", "filter": TWO}),
    "explain a group": _explain({"aggregate": "c", "pipeline": [GROUP], "cursor": {}}),
    "getMore": lambda db: list(db.c.find(TWO, batch_size=2)),
    "ping": lambda db: db.command("ping"),
}


def _counters(client: Any) -> dict:
    cache = client.admin.command("serverStatus")["metrics"]["query"]["planCache"]
    return {
        "totalQueryShapes": cache["totalQueryShapes"],
        **{
            f"{engine}.{name}": n
            for engine in ("classic", "sbe")
            for name, n in cache[engine].items()
        },
    }


def _moved(client: Any, run: Callable[[Any], Any], times: int = 3) -> list[dict]:
    """How `run` moves the counters, each time, from an empty cache."""
    db = client[DB]
    for name in ("c", "o"):
        db.command({"planCacheClear": name})
    out = []
    before = _counters(client)
    for _ in range(times):
        run(db)
        after = _counters(client)
        out.append({k: int(after[k] - before[k]) for k in sorted(after) if after[k] != before[k]})
        before = after
    return out


@pytest.fixture(scope="module", autouse=True)
def _filled(rust_mongo: Any, mongod_rs: Any) -> None:
    for client in (rust_mongo, mongod_rs):
        client.drop_database(DB)
        db = client[DB]
        db.c.insert_many([{"_id": i, "a": i, "b": i % 3, "g": [i % 7, 1]} for i in range(300)])
        db.o.insert_many([{"_id": i, "a": i, "b": i % 3} for i in range(50)])
        for name in ("a", "b"):
            db.c.create_index(name)
            db.o.create_index(name)
        db.c.create_index([("b", 1), ("a", 1)])


@pytest.mark.parametrize("name", list(OPERATIONS))
def test_what_an_operation_finds(rust_mongo: Any, mongod_rs: Any, name: str) -> None:
    run = OPERATIONS[name]
    same(_moved(rust_mongo, run), _moved(mongod_rs, run))


def test_the_fields(rust_mongo: Any, mongod_rs: Any) -> None:
    def shape(client: Any) -> dict:
        cache = client.admin.command("serverStatus")["metrics"]["query"]["planCache"]
        return {k: list(v) if isinstance(v, dict) else type(v).__name__ for k, v in cache.items()}

    same(shape(rust_mongo), shape(mongod_rs))


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize(
    "stages",
    [[{"$match": TWO}], [{"$match": TWO}, GROUP], [{"$match": {"b": {"$gt": 0}}}, GROUP]],
    ids=["match", "group", "group of its keys"],
)
def test_an_explained_query_leaves_no_entry(
    rust_mongo: Any, mongod_rs: Any, stages: list, verbosity: str
) -> None:
    def entries(client: Any) -> int:
        db = client[DB]
        db.command({"planCacheClear": "c"})
        explained = {"aggregate": "c", "pipeline": stages, "cursor": {}}
        for _ in range(3):
            db.command({"explain": explained, "verbosity": verbosity})
        return len(list(db.c.aggregate([{"$planCacheStats": {}}])))

    ours = entries(rust_mongo)
    same(ours, entries(mongod_rs))
    assert ours == 0
