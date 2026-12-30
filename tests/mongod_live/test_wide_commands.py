"""Commands as wide as mongod takes them cost in step with their width.

Each of these looked for every name among the ones before it, or looked at a
whole list for every document, so four times the fields took sixteen times as
long: 100,000 fields in a projection took 20 s to run and 31 s to explain
(issues #2539, #2540 and #3749; measured 2026-12-30).
"""

from __future__ import annotations

import time
from typing import Any

import bson
import pytest
from bson.decimal128 import Decimal128
from bson.raw_bson import RawBSONDocument

from tests.mongod_live.conftest import same


def _explained(db: Any, command: dict) -> Any:
    reply = db.command({"explain": command, "verbosity": "queryPlanner"})
    return reply["ok"]


def _group(n: int) -> dict:
    return {"$group": {"_id": None, **{f"a{i}": {"$min": f"$f{i}"} for i in range(n)}}}


def _object_key(n: int) -> dict:
    return {"$group": {"_id": {f"k{i}": f"$f{i}" for i in range(n)}}}


_LOOKUP = {"$lookup": {"from": "o", "localField": "f0", "foreignField": "_id", "as": "j"}}


def _bulk(db: Any, n: int) -> Any:
    return db.client.admin.command(
        {
            "bulkWrite": 1,
            "ops": [{"delete": i, "filter": {}, "multi": False} for i in range(n)],
            "nsInfo": [{"ns": f"wide_absent.c{i}"} for i in range(n)],
        }
    )["nErrors"]


_WIDE: dict[str, Any] = {
    "group": lambda db, n: list(db.one.aggregate([_group(n)]))[0]["a0"],
    "group by an object": lambda db, n: list(db.one.aggregate([_object_key(n)]))[0]["_id"]["k0"],
    "explain group": lambda db, n: _explained(
        db, {"aggregate": "one", "pipeline": [_group(n)], "cursor": {}}
    ),
    "explain group by an object": lambda db, n: _explained(
        db, {"aggregate": "one", "pipeline": [_object_key(n)], "cursor": {}}
    ),
    "explain lookup and group": lambda db, n: _explained(
        db, {"aggregate": "one", "pipeline": [_LOOKUP, _group(n)], "cursor": {}}
    ),
    "projection": lambda db, n: list(db.one.find({}, {f"f{i}": 1 for i in range(n)})),
    "projection of paths": lambda db, n: list(
        db.one.find({}, {f"f{i // 10}x.g{i % 10}": 1 for i in range(n)})
    ),
    "explain projection": lambda db, n: _explained(
        db, {"find": "one", "projection": {f"f{i}": 1 for i in range(n)}}
    ),
    "$project": lambda db, n: list(
        db.one.aggregate([{"$project": {f"f{i}": 1 for i in range(n)}}])
    ),
    "$in of an index": lambda db, n: len(
        list(db.many.find({"a": {"$in": list(range(n))}}, limit=n, batch_size=n))
    ),
    "$nin": lambda db, n: len(
        list(db.many.find({"b": {"$nin": list(range(n))}}, limit=n, batch_size=n))
    ),
    "bulkWrite of absent collections": _bulk,
}


@pytest.mark.parametrize("shape", _WIDE)
def test_a_wide_command_costs_in_step_with_its_width(
    rust_mongo: Any, mongod_rs: Any, shape: str
) -> None:
    small, large = 10_000, 40_000

    # Each size's best of three is its cost: another process on the machine
    # can only add to a run, and one slow run at the large size read as
    # growth (CI, 2026-12-30: 9.0 times where the server's CPU time grew 4.4).
    def run(client: Any, runs: int) -> tuple[Any, float]:
        db = client.wide_commands
        if db.one.count_documents({}) == 0:
            db.one.insert_one({"_id": 1, "f0": 1, "f1": 2})
            db.o.insert_one({"_id": 1})
            db.many.create_index("a")
            db.many.insert_many([{"_id": i, "a": i, "b": i} for i in range(large)])
        answers, best = [], []
        for n in (small, large):
            took = []
            for _ in range(runs):
                started = time.monotonic()
                answer = _WIDE[shape](db, n)
                took.append(time.monotonic() - started)
            answers.append(answer)
            best.append(min(took))
        return answers, best[1] / (best[0] + 0.05)

    ours, growth = run(rust_mongo, 3)
    theirs, _ = run(mongod_rs, 1)
    same(ours, theirs)
    assert growth < 8, f"four times as wide took {growth:.1f} times as long"


@pytest.mark.parametrize(
    "projection",
    [
        {"a": 1, "a.b": 1},
        {"a.b": 1, "a": 1},
        {"a.b": 1, "a.b.c": 1},
        {"a.b.c": 1, "a.b": 1},
        {"a": {"b": 1}, "a.c": 1},
        {"a": {"b": 1}, "a.b": 1},
        {"a.b": 1, "a": {"c": 1}},
        {"b.c": 0, "_id": 0, "b.d": 0},
        {"a.$": 1, "b": 1},
        {"a.x": "$b", "a.y": 1},
    ],
    ids=str,
)
def test_paths_that_meet_are_told_apart(rust_mongo: Any, mongod_rs: Any, projection: dict) -> None:
    """The tree a projection is read into, by name instead of by search."""

    def answer(client: Any) -> Any:
        db = client.wide_paths
        db.c.replace_one({"_id": 1}, {"a": {"b": {"c": 1}, "c": 2}, "b": {"c": 3, "d": 4}}, True)
        found = db.command({"find": "c", "projection": projection}, check=False)
        plan = db.command(
            {"explain": {"find": "c", "projection": projection}, "verbosity": "queryPlanner"},
            check=False,
        )
        if not found["ok"]:
            return (found["code"], found["errmsg"]), (plan["code"], plan["errmsg"])
        planner = plan["queryPlanner"]
        return (
            found["cursor"]["firstBatch"],
            planner["winningPlan"],
            planner.get("planCacheShapeHash"),
        )

    same(answer(rust_mongo), answer(mongod_rs))


@pytest.mark.parametrize("length", [1, 40])
@pytest.mark.parametrize("operator", ["$in", "$nin"])
def test_undefined_in_a_list_is_refused(
    rust_mongo: Any, mongod_rs: Any, operator: str, length: int
) -> None:
    """The check is made once the hashed list, which holds none, is passed."""
    listed = bson.encode({"a": {operator: [None, *range(length)]}})
    # pymongo encodes no `undefined` (type 6): it takes the null's place.
    query = RawBSONDocument(listed.replace(b"\x0a0\x00", b"\x060\x00"))

    def answer(client: Any) -> Any:
        db = client.wide_undefined
        db.c.replace_one({"_id": 1}, {"a": 1}, True)
        reply = db.command({"find": "c", "filter": query}, check=False)
        return reply["code"], reply["errmsg"]

    same(answer(rust_mongo), answer(mongod_rs))


@pytest.mark.parametrize(
    "projection",
    [
        {"a": {"b": 1, "c": 1}},
        {"a.b": 1, "a-b": 1, "a_b": 1},
        {"a": {"$slice": 1}, "c": 1},
        {"a": {"$slice": ["$b", 1]}, "c": 1},
        {"a": {"$elemMatch": {"q": 1}}},
        {"a": {"b": 0}},
        {"a.x": {"$literal": 1}, "q": 1},
        {"a.q": {"$meta": "recordId"}, "b": 1},
        {"a": Decimal128("0"), "_id": 1},
        {"_id": "$b"},
        {"_id.x": 1, "b": 1},
        {"_id": 0, "a": "x"},
        {"a": {"$getField": "k"}},
        {"a": {"$getField": {"field": "k", "input": "$b"}}},
    ],
    ids=str,
)
def test_a_projection_names_the_fields_it_needs(
    rust_mongo: Any, mongod_rs: Any, projection: dict[str, Any]
) -> None:
    """They are part of the shape a query's plan is cached under."""

    def shape(client: Any) -> Any:
        db = client.wide_shapes
        db.c.replace_one({"_id": 1}, {"a": 1}, True)
        find = {"find": "c", "filter": {"a.b": 1}, "projection": projection}
        return db.command("explain", find)["queryPlanner"]["planCacheShapeHash"]

    same(shape(rust_mongo), shape(mongod_rs))


@pytest.mark.parametrize("field", ["k", {"$const": "k"}, {"$literal": "a.b"}], ids=str)
@pytest.mark.parametrize(
    "stage",
    [
        {"$addFields": {"k": 7}},
        {"$project": {"k": "$z", "s": 1}},
        {"$project": {"k": 0}},
        {"$group": {"_id": "$z", "k": {"$sum": 1}}},
        {"$lookup": {"from": "c", "localField": "z", "foreignField": "z", "as": "k"}},
    ],
    ids=str,
)
def test_a_match_on_get_field_reads_the_stage_ahead(
    rust_mongo: Any, mongod_rs: Any, stage: dict[str, Any], field: Any
) -> None:
    """It was moved ahead of the stage, and matched the stored field."""

    def rows(client: Any) -> Any:
        db = client.wide_get_field
        db.c.drop()
        db.c.insert_many([{"_id": i, "z": i % 2, "k": 5 + i % 3, "a.b": i} for i in range(6)])
        got = []
        for value in (1, 3, 5, 7):
            match = {"$match": {"$expr": {"$eq": [{"$getField": field}, value]}}}
            got.append(list(db.c.aggregate([stage, match, {"$sort": {"_id": 1}}])))
        return got

    same(rows(rust_mongo), rows(mongod_rs))


def test_an_error_names_the_document_get_field_read(rust_mongo: Any, mongod_rs: Any) -> None:
    def refusal(client: Any) -> Any:
        db = client.wide_get_field
        db.e.replace_one({"_id": 1}, {"k": 5, "z": 1}, True)
        stage = {"$replaceWith": {"$getField": "k"}}
        reply = db.command({"aggregate": "e", "pipeline": [stage], "cursor": {}}, check=False)
        return reply["code"], reply["errmsg"]

    same(refusal(rust_mongo), refusal(mongod_rs))
