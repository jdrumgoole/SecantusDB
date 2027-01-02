"""What a command examines through its ``$unionWith``s, and where it reads a
time-series, an empty or a missing collection, compared with mongod (measured
8.2.11, 2027-01-01). A union adds what it examined when it runs out, and again
when a stage behind it closes it. The profiler shows the counts, those of each
``getMore`` included."""

from __future__ import annotations

import datetime
from typing import Any

import pytest

from tests.mongod_live.conftest import same

Stage = dict[str, Any]


def _union(*pipeline: Stage, coll: str = "f") -> Stage:
    return {"$unionWith": {"coll": coll, "pipeline": list(pipeline)}}


def _facet(*pipelines: list[Stage]) -> Stage:
    return {"$facet": {chr(97 + i): p for i, p in enumerate(pipelines)}}


def _lookup(local: str = "k", foreign: str = "n", frm: str = "g") -> Stage:
    return {"$lookup": {"from": frm, "localField": local, "foreignField": foreign, "as": "q"}}


_COUNT: Stage = {"$group": {"_id": None, "n": {"$sum": 1}}}
_EACH: Stage = {"$group": {"_id": "$_id"}}
_BY_K: Stage = {"$group": {"_id": "$k", "n": {"$sum": 1}}}
_SORT: Stage = {"$sort": {"zz": 1}}
_BUCKETS: Stage = {"$bucketAuto": {"groupBy": "$_id", "buckets": 5}}
_WINDOW: Stage = {"$setWindowFields": {"sortBy": {"_id": 1}, "output": {"n": {"$sum": 1}}}}
_ONE: list[Stage] = [{"$limit": 1}]
_ALL: list[Stage] = [{"$match": {}}]
_F = _union()
_G = _union(coll="g")

UNIONS: dict[str, list[Stage]] = {
    "alone": [_F],
    "two": [_F, _G],
    "nested": [_union(_G)],
    "a limit met in it": [_F, {"$limit": 100}],
    "a limit met ahead of it": [_F, {"$limit": 10}],
    "a limit not met": [_F, {"$limit": 300}],
    "a skip and a limit": [_F, {"$skip": 20}, {"$limit": 50}],
    "a group of one": [_F, _COUNT],
    "a group of many": [_F, _EACH],
    "a sort": [_F, _SORT],
    "a window": [_F, _WINDOW],
    "buckets": [_F, _BUCKETS],
    "two groups": [_F, _EACH, _COUNT],
    "a group and a limit": [_F, _EACH, {"$limit": 3}],
    "a group and a union": [_F, _COUNT, _G],
    "a group on both sides": [_EACH, _F, _COUNT],
    "a limit and a group": [_F, {"$limit": 100}, _COUNT],
    "an early limit and a group": [_F, {"$limit": 20}, _EACH],
    "two and a group": [_F, _G, _COUNT],
    "nested and a group": [_union(_G), _COUNT],
    "a group in it": [_union(_EACH), _COUNT],
    "a group of index keys in it": [_union(_BY_K), _COUNT],
    "a window in it": [_union(_WINDOW), _COUNT],
    "nothing left of it": [_F, {"$match": {"zz": 7}}, _EACH],
    "a facet": [_F, _facet(_ALL)],
    "a facet that ends early": [_F, _facet(_ONE)],
    "a facet of a group": [_F, _facet([_COUNT])],
    "a facet of two that end early": [_F, _facet(_ONE, _ONE)],
    "a facet of both": [_F, _facet(_ONE, [_COUNT])],
    "a facet of both, turned": [_F, _facet([_COUNT], _ALL)],
    "a facet of three groups": [_F, _facet([_COUNT], [_COUNT], [_COUNT])],
    "a facet over nothing": [_F, {"$match": {"zz": 7}}, _facet([_COUNT], [_COUNT])],
    "a limit and a facet": [_F, {"$limit": 300}, _facet([_COUNT])],
    "two and a facet": [_F, _G, _facet(_ALL)],
    "an index": [_union({"$match": {"k": {"$lt": 5}}}), _COUNT],
    "a sort and a limit in it": [_union({"$sort": {"k": 1}}, {"$limit": 7}), _EACH],
    "a limit in it": [_union({"$limit": 7}), _EACH],
    "an index and a limit in it": [_union({"$match": {"k": 3}}, {"$limit": 7})],
    "an index and a group in it": [_union({"$match": {"k": {"$lt": 5}}}, _BY_K), _COUNT],
    "a count in it": [_union({"$match": {"k": {"$lt": 5}}}, _COUNT)],
    "a view": [_union(coll="v"), _COUNT],
    "a missing collection": [_union(coll="none"), _COUNT],
    "in a join": [
        {"$limit": 2},
        {"$lookup": {"from": "f", "as": "q", "pipeline": [_G, _COUNT]}},
    ],
}

SERIES: dict[str, list[Stage]] = {
    "all": [],
    "a join": [_lookup()],
    "a join on an index": [_lookup(foreign="b")],
    "a group and a join": [_BY_K, _lookup("_id")],
    "a join and a group": [_lookup(), _BY_K],
    "a match and a join": [{"$match": {"z": 1}}, _lookup()],
    "a match on the meta field": [{"$match": {"k": 1}}, _lookup()],
    "nothing matched": [{"$match": {"z": 9}}, _lookup()],
    "a sort and a join": [{"$sort": {"k": 1}}, _lookup()],
    "a limit and a join": [{"$limit": 2}, _lookup()],
    "sorted by count": [{"$sortByCount": "$k"}],
}

JOINS: dict[str, list[Stage]] = {
    "a join": [_lookup()],
    "two joins": [_lookup(), _lookup("_id")],
    "nothing matched": [{"$match": {"zz": 9}}, _lookup()],
    "a join and a group": [_lookup(), _BY_K],
    "a group and a join": [_BY_K, _lookup()],
    "a limit and a join": [{"$match": {"zz": 9}}, {"$limit": 3}, _lookup(), _BY_K],
}


def _seed(client: Any, name: str) -> Any:
    client.drop_database(name)
    db = client[name]
    db.o.insert_many([{"_id": i, "k": i % 4} for i in range(1000, 1040)])
    db.f.insert_many([{"_id": i, "k": i % 20} for i in range(200, 400)])
    db.g.insert_many([{"_id": i, "n": i % 3, "b": i % 5} for i in range(30)])
    db.f.create_index("k")
    db.g.create_index("b")
    db.create_collection("v", viewOn="f", pipeline=[{"$match": {"k": {"$lt": 3}}}])
    db.create_collection("e")
    # More than is held: its pipelines pull, and spill what they keep.
    pad = "x" * 9_000
    for at in range(0, 2_400, 400):
        db.large.insert_many([{"_id": i, "k": i % 20, "p": pad} for i in range(at, at + 400)])
    db.large.create_index("k")
    db.command("create", "ts", timeseries={"timeField": "t", "metaField": "k"})
    start = datetime.datetime(2026, 1, 1)
    hour = datetime.timedelta(hours=1)
    db.ts.insert_many([{"t": start + i * hour, "k": i % 3, "z": i % 2} for i in range(9)])
    db.command("profile", 2)
    return db


@pytest.fixture(scope="module")
def dbs(rust_mongo: Any, mongod: Any) -> Any:
    name = "union_examined"
    yield _seed(rust_mongo, name), _seed(mongod, name)
    for client in (rust_mongo, mongod):
        client[name].command("profile", 0)
        client.drop_database(name)


def _examined(db: Any, coll: str, pipeline: list[Stage], tag: str, size: int) -> list[Any]:
    cursor = db[coll].aggregate(pipeline, comment=tag, batchSize=size)
    rows = len(list(cursor))
    ran = {"$or": [{"command.comment": tag}, {"originatingCommand.comment": tag}]}
    entries = db["system.profile"].find(ran).sort("ts", 1)
    counts = [(e["keysExamined"], e["docsExamined"]) for e in entries if "docsExamined" in e]
    assert counts, "the profiler recorded nothing"
    return [rows, counts]


@pytest.mark.parametrize("size", [101, 1000])
@pytest.mark.parametrize("shape", UNIONS)
def test_what_a_union_examined(dbs: Any, shape: str, size: int) -> None:
    tag = f"union {shape} {size}"
    ours, theirs = (_examined(db, "o", UNIONS[shape], tag, size) for db in dbs)
    same(ours, theirs)


def _over(coll: str, pipeline: list[Stage]) -> list[Stage]:
    """`pipeline`, its unions of ``f`` of `coll`."""
    return [
        {"$unionWith": {**s["$unionWith"], "coll": coll}}
        if s.get("$unionWith", {}).get("coll") == "f"
        else s
        for s in pipeline
    ]


@pytest.mark.parametrize("large", ["ahead of it", "in it"])
@pytest.mark.parametrize("shape", [s for s in UNIONS if "in a join" not in s])
def test_what_a_union_examined_past_what_is_held(dbs: Any, shape: str, large: str) -> None:
    """In all its batches: where one ends goes by how much is read at a time."""
    coll, pipeline = "large", UNIONS[shape]
    if large == "in it":
        coll, pipeline = "o", _over("large", pipeline)
    if "facet" in shape:
        # Its one document must fit in a reply.
        pipeline = [*pipeline, {"$project": {"n": {"$size": "$a"}}}]
    tag = f"large {shape} {large}"
    counts = []
    for db in dbs:
        rows, batches = _examined(db, coll, pipeline, tag, 1000)
        counts.append([rows, *map(sum, zip(*batches, strict=True))])
    same(*counts)


@pytest.mark.parametrize("where", ["top", "union", "union and a group"])
@pytest.mark.parametrize("shape", SERIES)
def test_what_a_time_series_read_examined(dbs: Any, shape: str, where: str) -> None:
    pipeline = SERIES[shape]
    if where != "top":
        pipeline = [_union(*pipeline, coll="ts")] + ([_COUNT] if where != "union" else [])
    coll = "ts" if where == "top" else "o"
    tag = f"series {shape} {where}"
    ours, theirs = (_examined(db, coll, pipeline, tag, 101) for db in dbs)
    same(ours, theirs)


@pytest.mark.parametrize("coll", ["e", "none", "o"])
@pytest.mark.parametrize("shape", JOINS)
def test_what_a_join_of_no_documents_examined(dbs: Any, shape: str, coll: str) -> None:
    tag = f"join {shape} {coll}"
    ours, theirs = (_examined(db, coll, JOINS[shape], tag, 101) for db in dbs)
    same(ours, theirs)


@pytest.mark.parametrize(
    "stages",
    [
        [{"$limit": 3}, {"$group": {"_id": "$k"}}, {"$sort": {"_id": 1}}],
        [{"$group": {"_id": None, "first": {"$first": "$_id"}, "all": {"$push": "$_id"}}}],
        [{"$limit": 30}, {"$group": {"_id": None, "sum": {"$sum": "$_id"}}}],
        [{"$skip": 5}, {"$limit": 3}, {"$group": {"_id": None, "all": {"$push": "$_id"}}}],
    ],
    ids=["limit and group", "first and push", "limit and sum", "skip and limit"],
)
@pytest.mark.parametrize("coll", ["f", "v"])
def test_a_unions_pipeline_reads_in_its_plans_order(
    dbs: Any, coll: str, stages: list[Stage]
) -> None:
    pipeline = [{"$match": {"_id": -1}}, _union({"$match": {"k": {"$gt": 1}}}, *stages, coll=coll)]
    ours, theirs = (list(db.o.aggregate(pipeline)) for db in dbs)
    same(ours, theirs)
