"""Queries that are long rather than hard: a large ``$in``, a wide ``$or``, a
pipeline of a thousand stages, a wide partial index filter.

The answers are compared with mongod's. The time is bounded too: each of these
took minutes on the Rust server while its cost grew with the square or the cube
of the length, and takes about a second now, so a bound of 20 seconds tells the
two apart on a slow machine."""

from __future__ import annotations

import time
from collections.abc import Callable
from typing import Any

import pytest
from bson import Decimal128, Int64
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same

SECONDS = 20


def _db(client: Any) -> Any:
    client.drop_database("long_queries")
    return client.long_queries


def _soon(run: Callable[[], Any]) -> Any:
    began = time.monotonic()
    out = run()
    took = time.monotonic() - began
    assert took < SECONDS, f"took {took:.1f} s"
    return out


def _explained(db: Any, cmd: dict[str, Any], verbosity: str = "queryPlanner") -> Any:
    try:
        return _soon(lambda: db.command("explain", cmd, verbosity=verbosity))["ok"]
    except OperationFailure as e:
        return [e.code, (e.details or {}).get("errmsg")]


VALUES = [
    3,
    Int64(3),
    3.0,
    Decimal128("3"),
    2.5,
    Decimal128("2.50"),
    "x",
    "X",
    None,
    True,
    float("nan"),
    [99, 4],
    [99, [4]],
    [[4]],
    [{"x": 4}, 99],
    [{"x": 4}, 4],
    [None],
    [],
    {"x": 4},
    {"0": 4},
]


@pytest.mark.parametrize("indexed", [True, False])
@pytest.mark.parametrize("path", ["a", "a.0", "a.x"])
@pytest.mark.parametrize("op", ["$in", "$nin"])
def test_a_long_list_matches_what_mongod_matches(
    rust_mongo, mongod, op: str, path: str, indexed: bool
) -> None:
    def run(client: Any) -> Any:
        db = _db(client)
        db.c.insert_many([{"_id": i, "a": v} for i, v in enumerate(VALUES)] + [{"_id": -1}])
        if indexed:
            db.c.create_index(path)
        wanted = [*range(40), 2.5, "x", True, float("nan"), Decimal128("77.5")]
        found = db.c.find({path: {op: wanted}, "_id": {"$gte": -1}}, batch_size=4)
        return sorted(d["_id"] for d in found)

    same(run(rust_mongo), run(mongod))


def test_a_long_list_costs_in_step_with_its_length(rust_mongo) -> None:
    db = _db(rust_mongo)
    n = 60_000
    db.c.create_index("a")
    db.c.insert_many([{"_id": i, "a": [i]} for i in range(n)])
    query = {"a": {"$in": list(range(n))}}
    assert _soon(lambda: sum(1 for _ in db.c.find(query))) == n
    assert _explained(db, {"find": "c", "filter": query}, "executionStats") == 1.0


@pytest.mark.parametrize("distinct", [True, False])
def test_a_wide_or_costs_in_step_with_its_width(rust_mongo, distinct: bool) -> None:
    db = _db(rust_mongo)
    db.c.insert_one({"p3": 1, "a": 3})
    wide = [{f"p{i}": 1} if distinct else {"a": i} for i in range(50_000)]
    assert _soon(lambda: len(list(db.c.find({"$or": wide})))) == 1


def test_a_wide_partial_filter_is_planned(rust_mongo) -> None:
    db = _db(rust_mongo)
    db.c.insert_one({"a": 1, "g7": "x"})
    held = {"$or": [{f"f{i}": "x"} for i in range(2000)]}
    db.c.create_index("a", partialFilterExpression=held)
    asked = {"$or": [{f"g{i}": "x"} for i in range(2000)]}
    assert _soon(lambda: len(list(db.c.find(asked)))) == 1


@pytest.mark.parametrize("second", [{"$match": {"other": 1}}, {"$skip": 1}])
def test_a_pipeline_of_a_thousand_stages_is_explained(
    rust_mongo, mongod, second: dict[str, Any]
) -> None:
    def run(client: Any) -> Any:
        db = _db(client)
        db.c.insert_one({"other": 1})
        long = [{"$addFields": {"spin": 1}}] * 500 + [second] * 500
        return [
            _explained(db, {"aggregate": "c", "pipeline": p, "cursor": {}})
            for p in (long, [*long, second])
        ]

    same(run(rust_mongo), run(mongod))


def test_a_group_of_many_fields_is_explained(rust_mongo) -> None:
    db = _db(rust_mongo)
    db.c.insert_one({"f0": 1})
    group: dict[str, Any] = {"_id": None} | {f"a{i}": {"$min": f"$f{i}"} for i in range(30_000)}
    cmd = {"aggregate": "c", "pipeline": [{"$group": group}], "cursor": {}}
    assert _explained(db, cmd) == 1.0


def _reads(view: str) -> dict[str, dict[str, Any]]:
    match = [{"$match": {"a": 1}}]

    def through(*stages: dict[str, Any], on: str = "c") -> dict[str, Any]:
        return {"aggregate": on, "pipeline": list(stages), "cursor": {}}

    def lookup(pipeline: list[dict[str, Any]]) -> dict[str, Any]:
        return {"$lookup": {"from": view, "as": "x", "pipeline": pipeline}}

    return {
        "find": {"find": view},
        "find a": {"find": view, "filter": {"a": 1}},
        "count": {"count": view},
        "count a": {"count": view, "query": {"a": 1}},
        "distinct": {"distinct": view, "key": "a"},
        "aggregate": through(on=view),
        "aggregate a": through(*match, on=view),
        "$lookup": through(lookup([])),
        "$lookup a": through(lookup(match)),
        "$unionWith": through({"$unionWith": view}),
        "$unionWith a": through({"$unionWith": {"coll": view, "pipeline": match}}),
        "nested": through({"$facet": {"f": [lookup(match)]}}),
        "a view that looks it up": {"find": f"over_{view}"},
    }


@pytest.mark.parametrize("view", ["v1", "v2", "v3"])
@pytest.mark.parametrize("read", list(_reads("v")))
def test_views_cannot_carry_a_pipeline_past_the_limit(
    rust_mongo, mongod, view: str, read: str
) -> None:
    """Views of 500, 1,000 and 1,001 stages, read alone and with a stage more."""

    def run(client: Any) -> Any:
        db = _db(client)
        db.c.insert_one({"other": 1})
        on = "c"
        for name, stages in (("v1", 500), ("v2", 500), ("v3", 1)):
            db.command("create", name, viewOn=on, pipeline=[{"$addFields": {"s": 1}}] * stages)
            on = name
        over = {"$lookup": {"from": view, "as": "x", "pipeline": [{"$match": {"a": 1}}]}}
        db.command("create", f"over_{view}", viewOn="c", pipeline=[over])
        cmd = _reads(view)[read]
        try:
            ran = db.command(cmd)["ok"]
        except OperationFailure as e:
            ran = [e.code, (e.details or {}).get("errmsg")]
        return [ran, _explained(db, cmd)]

    same(run(rust_mongo), run(mongod))


def test_a_read_out_of_time_is_answered(rust_mongo) -> None:
    """One whose budget ran out with documents in hand closed the connection."""
    db = _db(rust_mongo)
    db.c.insert_one({"a": 3})
    wide = {"$or": [{"a": i} for i in range(20_000)]}
    codes = set()
    for budget in (1, 5, 20, 50, 100, 200):
        try:
            assert len(db.command("find", "c", filter=wide, maxTimeMS=budget)["cursor"]) == 3
        except OperationFailure as e:
            codes.add(e.code)
    assert codes == {50}
