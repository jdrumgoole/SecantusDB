"""`$densify` and `$fill` against mongod (8.2.11, 2027-01-02): the documents
they make and their types, what they refuse and in which order, the limits
they run under, and how `explain` lists them."""

from __future__ import annotations

import datetime
import re
import sys
from typing import Any

import pytest
from bson import Decimal128, Int64

from tests.mongod_live.conftest import mongo_answer, same

_DB = "densify_fill"
_DAY = datetime.datetime(2026, 1, 1)
_LOCF = {"method": "locf"}
_LINEAR = {"method": "linear"}


def _densify(
    step: Any = 1, bounds: Any = "full", field: str = "v", by: Any = None, **unit: Any
) -> dict[str, Any]:
    spec: dict[str, Any] = {"field": field}
    if by is not None:
        spec["partitionByFields"] = by
    return {"$densify": {**spec, "range": {"step": step, "bounds": bounds, **unit}}}


def _fill(output: Any, **rest: Any) -> dict[str, Any]:
    return {"$fill": {**rest, "output": output}}


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod_rs):
        client.drop_database(_DB)
        db = client[_DB]
        for name in ("c", "indexed"):
            db[name].insert_many(
                [
                    {
                        "_id": i,
                        "a": i % 2,
                        "v": i * 2,
                        "t": _DAY + datetime.timedelta(days=i * 2),
                        "z": None if i % 3 else i,
                        "s": "ab"[i % 2],
                        "b": {"c": i % 2},
                        "arr": [{"q": None}, {"p": i}],
                    }
                    for i in range(8)
                ]
            )
        db.indexed.create_index("v")
        db.indexed.create_index([("a", 1), ("v", 1)])
        db.create_collection("empty")
    return rust_mongo[_DB], mongod_rs[_DB]


def _sorted_types(answer: tuple) -> tuple:
    """`answer` with the types its message accepts in alphabetical order."""
    return tuple(
        re.sub(
            r"(?<=expected types '\[)[^\]]*",
            lambda m: ", ".join(sorted(m[0].split(", "))),
            part,
        )
        if isinstance(part, str)
        else part
        for part in answer
    )


def _answers(seeded: tuple[Any, Any], coll: str, pipeline: list[Any]) -> None:
    ours, theirs = (mongo_answer(lambda db=db: list(db[coll].aggregate(pipeline))) for db in seeded)
    same(ours, theirs)


_STEPS = {
    "int": 1,
    "long": Int64(1),
    "half": 0.5,
    "double": 1.0,
    "decimal": Decimal128("1"),
}
_BOUNDS: dict[str, Any] = {
    "ints": [0, 3],
    "longs": [Int64(0), Int64(3)],
    "doubles": [0.0, 3.0],
    "decimals": [Decimal128("0"), Decimal128("3")],
    "mixed": [0, 3.0],
    "same": [2, 2],
    "down": [3, 0],
    "full": "full",
}


@pytest.mark.parametrize("bounds", _BOUNDS)
@pytest.mark.parametrize("step", _STEPS)
@pytest.mark.parametrize("coll", ["c", "empty"])
def test_the_types_of_what_densify_makes(
    seeded: tuple[Any, Any], coll: str, step: str, bounds: str
) -> None:
    _answers(seeded, coll, [_densify(_STEPS[step], _BOUNDS[bounds])])


_REFUSED_DENSIFY: dict[str, Any] = {
    "a step down": _densify(-1),
    "no step": _densify(0),
    "part of a unit": _densify(1.5, field="t", unit="day"),
    "a whole double of a unit": _densify(1.0, field="t", unit="day"),
    "a unit of numbers": _densify(1, [0, 3], unit="day"),
    "dates and no unit": _densify(1, [_DAY, _DAY]),
    "one bound": _densify(1, [1]),
    "three bounds": _densify(1, [1, 2, 3]),
    "a word": _densify(1, "foo"),
    "strings": _densify(1, ["a", "b"]),
    "not a number": _densify(float("nan")),
    "partition of none": _densify(1, "partition"),
    "its own partition": _densify(by=["v"]),
    "a partition above it": _densify(field="v.a", by=["v"]),
    "no such unit": _densify(1, unit="x"),
    "a unit that is a number": _densify(1, unit=1),
    "no such unit, and a bad step": _densify("a", unit="x"),
    "of strings": _densify(field="s"),
    "no field": {"$densify": {"range": {"step": 1, "bounds": "full"}}},
    "unknown": {"$densify": {"field": "v", "q": 1, "range": {"step": 1, "bounds": "full"}}},
}


@pytest.mark.parametrize("coll", ["c", "empty"])
@pytest.mark.parametrize("name", _REFUSED_DENSIFY)
def test_what_densify_refuses(seeded: tuple[Any, Any], name: str, coll: str) -> None:
    pipeline = [_REFUSED_DENSIFY[name]]
    ours, theirs = (mongo_answer(lambda db=db: list(db[coll].aggregate(pipeline))) for db in seeded)
    if not sys.platform.startswith("linux"):
        # The accepted types are a set that each build of mongod prints in its
        # own order; this server prints the Linux build's (CI, 2027-01-02).
        ours, theirs = _sorted_types(ours), _sorted_types(theirs)
    same(ours, theirs)


_FILLS: dict[str, Any] = {
    "locf, unsorted": _fill({"z": _LOCF}),
    "locf": _fill({"z": _LOCF}, sortBy={"v": 1}),
    "locf down": _fill({"z": _LOCF}, sortBy={"v": -1}),
    "linear": _fill({"z": _LINEAR}, sortBy={"v": 1}),
    "linear, unsorted": _fill({"z": _LINEAR}),
    "linear by two": _fill({"z": _LINEAR}, sortBy={"v": 1, "a": 1}),
    "linear of strings": _fill({"s": _LINEAR}, sortBy={"v": 1}),
    "linear over equals": _fill({"z": _LINEAR}, sortBy={"a": 1}),
    "by a field": _fill({"z": _LOCF}, sortBy={"v": 1}, partitionByFields=["a"]),
    "by two fields": _fill({"z": _LOCF}, sortBy={"v": 1}, partitionByFields=["a", "b.c"]),
    "by a document": _fill({"z": _LOCF}, sortBy={"v": 1}, partitionBy={"p": "$a"}),
    "by an array": _fill({"z": _LOCF}, sortBy={"v": 1}, partitionByFields=["arr"]),
    "a value": _fill({"z": {"value": "$a"}}),
    "a value under arrays": _fill({"arr.q": {"value": 1}}),
    "locf under arrays": _fill({"arr.q": _LOCF}, sortBy={"v": 1}),
    "a value, then locf": _fill({"n": {"value": "$z"}, "z": _LOCF}, sortBy={"v": 1}),
    "no output": _fill({}),
    "one output in another": _fill({"z": _LOCF, "z.a": _LOCF}),
    "no such method": _fill({"z": {"method": "foo"}}),
    "both partitions": _fill({"z": _LOCF}, partitionBy={"p": "$a"}, partitionByFields=["a"]),
    "a bad partition of a value": _fill({"z": {"value": 2}}, partitionBy="a"),
    "a bad sort of a value": _fill({"z": {"value": 2}}, sortBy={"v": 2}),
}


@pytest.mark.parametrize("coll", ["c", "indexed", "empty"])
@pytest.mark.parametrize("name", _FILLS)
def test_fill(seeded: tuple[Any, Any], name: str, coll: str) -> None:
    _answers(seeded, coll, [_FILLS[name]])


def _plan(reply: Any) -> Any:
    """The stages `explain` lists, and the plan under the first."""
    stages = reply.get("stages") or [reply]
    query = (stages[0].get("$cursor") or stages[0])["queryPlanner"]["winningPlan"]
    plan, node = [], query.get("queryPlan", query)
    while node:
        kept = ("stage", "sortPattern", "transformBy", "keyPattern", "limitAmount")
        plan.append({k: node[k] for k in kept if k in node})
        node = node.get("inputStage")
    return [plan, *stages[1:]]


_BY_V = {"$sort": {"v": 1}}
_EXPLAINED: dict[str, list[Any]] = {
    "densify": [_densify()],
    "densify by": [_densify(by=["a", "b.c"])],
    "densify a partition": [_densify(1, "partition", by=["a"])],
    "densify a range": [_densify(1, [0, 5])],
    "densify days": [_densify(1, field="t", unit="day")],
    "sorted after": [_densify(), _BY_V],
    "sorted by another after": [_densify(), {"$sort": {"a": 1}}],
    "sorted after a range": [_densify(1, [0, 20]), _BY_V],
    "sorted after, by": [_densify(by=["a"]), {"$sort": {"a": 1, "v": 1}}],
    "sorted ahead": [{"$sort": {"a": 1}}, _densify()],
    "grouped": [_densify(), {"$group": {"_id": "$a"}}],
    "counted": [_densify(), {"$count": "n"}],
    "projected": [_densify(), {"$project": {"v": 1}}],
    "filtered": [_densify(), {"$match": {"a": 1}}],
    "fill": [_FILLS["locf"]],
    "fill by": [_FILLS["by two fields"]],
    "fill by a document": [_FILLS["by a document"]],
    "fill a value": [_FILLS["a value"]],
    "fill both": [_FILLS["a value, then locf"]],
    "fill, grouped": [_FILLS["locf"], {"$group": {"_id": "$z"}}],
    "both": [_densify(), _FILLS["locf"]],
    "in a facet": [{"$facet": {"x": [_densify(), _BY_V], "y": [_FILLS["by a field"]]}}],
}


@pytest.mark.parametrize("coll", ["c", "indexed"])
@pytest.mark.parametrize("name", _EXPLAINED)
def test_explained(seeded: tuple[Any, Any], name: str, coll: str) -> None:
    command = {"aggregate": coll, "pipeline": _EXPLAINED[name], "cursor": {}}
    ours, theirs = (
        _plan(db.command("explain", command, verbosity="queryPlanner")) for db in seeded
    )
    same(ours, theirs)


@pytest.mark.parametrize(
    ("parameter", "limit", "partitions"),
    [
        ("internalQueryMaxAllowedDensifyDocs", 3, 1),
        ("internalDocumentSourceDensifyMaxMemoryBytes", 600, 5),
    ],
)
def test_the_limits_are_parameters(
    seeded: tuple[Any, Any], parameter: str, limit: int, partitions: int
) -> None:
    by = ["a"] if partitions == 1 else ["_id", "a", "b"]
    answers = []
    for db in seeded:
        admin = db.client.admin
        was = admin.command("getParameter", 1, **{parameter: 1})[parameter]
        bound = admin.command("setParameter", 1, **{parameter: limit})["was"]
        try:
            answer = mongo_answer(
                lambda db=db: list(db.c.aggregate([_densify(1, "partition", by=by)]))
            )
        finally:
            admin.command("setParameter", 1, **{parameter: was})
        refused = mongo_answer(
            lambda admin=admin: admin.command("setParameter", 1, **{parameter: -1})["was"]
        )
        answers.append([was, bound, answer, refused])
    same(*answers)
