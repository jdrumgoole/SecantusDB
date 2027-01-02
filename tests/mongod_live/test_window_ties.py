"""The order of what ties in a window, which decides what it adds up.

mongod's optimizer makes one `$sort` of a window's and of one that follows it,
runs none a densify's order already gives, and reads an index's order: each
orders the documents that tie in the window's own `sortBy`.
"""

from __future__ import annotations

import json
import random
import uuid
from typing import Any

import pytest

pytestmark = pytest.mark.mongod_live

_RUN = {"$sum": "$v", "window": {"documents": ["unbounded", "current"]}}
_X = {"x": 1}


def _window(sort: Any, by: Any = None, out: Any = None, name: str = "r") -> dict[str, Any]:
    spec: dict[str, Any] = {"output": {name: out or _RUN}}
    if by is not None:
        spec["partitionBy"] = by
    if sort is not None:
        spec["sortBy"] = sort
    return {"$setWindowFields": spec}


def _sort(**keys: int) -> dict[str, Any]:
    return {"$sort": keys}


_LONGER = _sort(x=1, v=1)
_DENSIFY = {"$densify": {"field": "x", "range": {"step": 1, "bounds": "full"}}}
_PARTED = {
    "$densify": {
        "field": "x",
        "partitionByFields": ["a"],
        "range": {"step": 1, "bounds": "partition"},
    }
}
_FILL = {"$fill": {"sortBy": _X, "output": {"n": {"method": "locf"}}}}
_UNWIND = {"$unwind": "$l"}
_KEY = {"$addFields": {"k": {"$meta": "sortKey"}}}
_RANK = {"$rank": {}}

_PIPELINES = {
    "longer": [_window(_X), _LONGER],
    "longer, down": [_window(_X), _sort(x=1, v=-1)],
    "same": [_window(_X), _sort(x=1)],
    "shorter": [_window({"x": 1, "v": 1}), _sort(x=1)],
    "another": [_window(_X), _sort(v=1)],
    "the other way": [_window(_X), _sort(x=-1, v=1)],
    "behind a set": [{"$set": {"q": 1}}, _window(_X), _LONGER],
    "two windows": [_window(_X), _window({"x": 1, "v": -1}, name="q")],
    "partition": [_window(_X, "$a"), _sort(a=1, x=1, v=1)],
    "partition and match": [_window(_X, "$a"), {"$match": {"a": 1}}, _sort(a=1, x=1, v=1)],
    "partition alone": [_window(None, "$a", {"$push": "$v"}), _sort(a=1, x=1)],
    "computed partition": [_window(_X, {"$mod": ["$v", 3]}), _sort(x=1)],
    "fill": [_FILL, _LONGER],
    "skip of none": [_window(_X), {"$skip": 0}, _LONGER],
    "limit": [_window(_X), _LONGER, {"$limit": 7}],
    "match between": [_window(_X), {"$match": {"v": {"$gt": 10}}}, _LONGER],
    "set between": [_window(_X), {"$set": {"k": 1}}, _LONGER],
    "unwind": [_UNWIND, _window(_X)],
    "unwind and sort": [_UNWIND, _window(_X), _LONGER],
    "unwind what it sorts": [_UNWIND, _window({"l": 1}), _sort(l=1, v=1)],
    "match, unwind": [{"$match": {"a": 1}}, _UNWIND, _window(_X), _LONGER],
    "densify": [_DENSIFY, _window(_X)],
    "densify and sort": [_DENSIFY, _window(_X), _LONGER],
    "densify behind": [_window(_X), _DENSIFY],
    "parted densify": [_PARTED, _window(_X, "$a")],
    "parted densify and sort": [_PARTED, _window(_X, "$a"), _sort(a=1, x=1, v=1)],
    "densify, rank": [_DENSIFY, _window(_X, out=_RANK)],
    "densify, key": [_DENSIFY, _window(_X), _KEY],
    "rank": [_window(_X, out=_RANK), _LONGER],
    "dense rank": [_window(_X, out={"$denseRank": {}}), _LONGER],
    "key": [_window(_X), _LONGER, _KEY],
    "range": [_window(_X, out={"$sum": "$v", "window": {"range": [-1, 0]}}), _LONGER],
    "shift": [_window(_X, out={"$shift": {"output": "$v", "by": 1}}), _LONGER],
    "sort, window, window": [_window(_X), _LONGER, _window(_X, out=_RANK, name="q")],
    "lookup": [
        {"$limit": 1},
        {"$lookup": {"from": "c", "pipeline": [_window(_X), _LONGER], "as": "q"}},
    ],
    "union": [{"$limit": 1}, {"$unionWith": {"coll": "c", "pipeline": [_window(_X), _LONGER]}}],
    "indexed lookup": [
        {"$limit": 1},
        {"$lookup": {"from": "c", "pipeline": [_window(_X)], "as": "q"}},
    ],
    "indexed union": [{"$limit": 1}, {"$unionWith": {"coll": "c", "pipeline": [_window(_X)]}}],
    "facet": [{"$facet": {"q": [_window(_X), _LONGER]}}],
    "group": [
        _window(_X),
        _LONGER,
        {"$group": {"_id": "$a", "q": {"$push": "$r"}}},
        _sort(_id=1),
    ],
}

_VIEWS = {"window": [_window(_X)], "window_sort": [_window(_X), _LONGER], "fill": [_FILL]}
_TAILS = {
    "alone": [],
    "sort": [_LONGER],
    "window": [_window({"x": 1, "v": -1}, name="q")],
}


@pytest.fixture(scope="module", params=["no index", "indexes"])
def seeded(request: Any, rust_mongo: Any, mongod_rs: Any) -> Any:
    name = "window_ties_" + request.param.replace(" ", "_")
    chosen = random.Random(4)
    docs = [
        {
            "_id": i,
            "x": chosen.randrange(6),
            "a": i % 2,
            "v": chosen.randrange(1000),
            "l": [i % 3, i % 4],
            "n": i if i % 5 == 0 else None,
        }
        for i in range(60)
    ]
    dbs = []
    for client in (mongod_rs, rust_mongo):
        client.drop_database(name)
        db = client[name]
        db.c.insert_many([dict(d) for d in docs])
        if request.param == "indexes":
            db.c.create_index("x")
            db.c.create_index([("x", 1), ("v", 1)])
        for view, pipeline in _VIEWS.items():
            db.create_collection(view, viewOn="c", pipeline=pipeline)
        dbs.append(db)
    yield dbs
    for db in dbs:
        db.client.drop_database(name)


def _compare(dbs: Any, coll: str, pipeline: list[Any]) -> None:
    theirs, ours = (list(db[coll].aggregate(pipeline)) for db in dbs)
    assert ours == theirs


@pytest.mark.parametrize("name", _PIPELINES)
def test_ties(seeded: Any, name: str) -> None:
    _compare(seeded, "c", _PIPELINES[name])


@pytest.mark.parametrize("tail", _TAILS)
@pytest.mark.parametrize("view", _VIEWS)
@pytest.mark.parametrize("read", ["view", "lookup", "union"])
def test_ties_in_a_view(seeded: Any, read: str, view: str, tail: str) -> None:
    stages = _TAILS[tail]
    if read == "view":
        _compare(seeded, view, stages)
        return
    if read == "lookup":
        join: dict[str, Any] = {"$lookup": {"from": view, "pipeline": stages, "as": "q"}}
    else:
        join = {"$unionWith": {"coll": view, "pipeline": stages}}
    _compare(seeded, "c", [{"$limit": 1}, join])


_PLANS = ["longer", "same", "two windows", "partition", "fill", "densify", "densify and sort"]


def _planned(db: Any, pipeline: list[Any], tag: str) -> dict[str, Any]:
    """What the `Slow query` line says of the plan."""
    db.command("profile", 0, slowms=-1)
    try:
        db.command("aggregate", "c", pipeline=pipeline, cursor={}, comment=tag)
    finally:
        db.command("profile", 0, slowms=100)
    lines = db.client.admin.command("getLog", "global")["log"]
    (line,) = [x for x in lines if '"Slow query"' in x and f'"{tag}"' in x]
    attr = json.loads(line)["attr"]
    names = ("planSummary", "planCacheShapeHash", "planCacheKey", "queryShapeHash", "hasSortStage")
    return {name: attr.get(name) for name in names}


@pytest.mark.parametrize("name", _PLANS)
def test_the_line_names_the_plan_of_the_sort(seeded: Any, name: str) -> None:
    tag = f"window_ties:{uuid.uuid4().hex}"
    theirs, ours = (_planned(db, _PIPELINES[name], tag) for db in seeded)
    assert ours == theirs
