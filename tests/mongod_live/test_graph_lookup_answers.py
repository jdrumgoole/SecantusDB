"""What a `$graphLookup` finds, against mongod 8.2.11.

It answered from a search of its own: at most 101 deep, no value inside an
array of documents, a null matched where mongod asks for one that is there,
expression errors and a bad `maxDepth` unnamed. mongod queries a depth at a
time, for the values its cache does not have (measured 2026-12-29).

The order of what it finds is a hash table's, so the arrays are compared as
sets.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import Decimal128, Int64, Regex

from tests.mongod_live.conftest import canonical, mongo_answer, same

NAN = float("nan")
COLLECTIONS: dict[str, list[dict[str, Any]]] = {
    "chain": [{"_id": i, "n": i, "next": i + 1} for i in range(250)],
    "odd": [
        {"_id": 1, "k": 1, "f": None},
        {"_id": 2, "k": 1.0, "f": [3, 4]},
        {"_id": 3, "k": [3, 5], "f": "x"},
        {"_id": 4, "f": 7},
        {"_id": 5, "k": None, "f": {"a": 1}},
        {"_id": 6, "k": {"a": 1}, "f": []},
        {"_id": 7, "k": "x", "f": [[3]]},
        {"_id": 8, "k": [], "f": NAN},
        {"_id": 9, "k": NAN, "f": 1},
        {"_id": 10, "k": "X", "f": 1},
        {"_id": 11, "k": [3], "f": 4},
        {"_id": 12, "k": 4, "f": Decimal128("1")},
        {"_id": 13, "k": [[3]], "f": 2},
        {"_id": 14, "k": Regex("x"), "f": 2},
    ],
    "deep": [
        {"_id": i, "a": [{"b": i}, {"b": i + 10}], "c": {"d": [{"e": i + 1}, {"e": i + 2}]}}
        for i in range(12)
    ],
    "seeds": [
        *(
            {"_id": i, "s": s}
            for i, s in enumerate(
                [1, 1.0, [1, 3], None, "x", "X", {"a": 1}, NAN, [], [[3]], Regex("x"), 7, 2, 4]
                + [[None], Decimal128("3"), None, Regex("x")]
            )
        ),
        {"_id": 99},
    ],
    "cased": [{"_id": "a", "k": "q"}, {"_id": "A", "k": "Q"}, {"_id": "b", "k": "r"}],
}
#: Past the size at which a joined collection's values are looked up.
MANY = [{"_id": 100 + i, "k": 1000 + i, "f": 1001 + i} for i in range(120)]


@pytest.fixture(scope="module", params=["few", "many"])
def loaded(request: Any, rust_mongo: Any, mongod: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod):
        client.drop_database("graph_answers")
        db = client.graph_answers
        for name, docs in COLLECTIONS.items():
            db[name].insert_many(docs)
        if request.param == "many":
            db.odd.insert_many(MANY)
            db.deep.insert_many(MANY)
        db.create_collection("view", viewOn="odd", pipeline=[{"$match": {"_id": {"$lt": 8}}}])
        db.create_collection("no_ids", viewOn="odd", pipeline=[{"$project": {"_id": 0}}])
    return rust_mongo.graph_answers, mongod.graph_answers


def graph(**spec: Any) -> dict[str, Any]:
    spec = {("from" if k == "source" else "as" if k == "to" else k): v for k, v in spec.items()}
    usual = {
        "from": "odd",
        "startWith": "$s",
        "connectFromField": "f",
        "connectToField": "k",
        "as": "m",
    }
    return {"$graphLookup": {**usual, **spec}}


UNWIND = {"$unwind": "$m"}
CASES: dict[str, list[dict[str, Any]]] = {
    "a chain of 250": [
        {"$limit": 1},
        graph(source="chain", startWith=0, connectFromField="next", connectToField="n"),
    ],
    "every type": [graph()],
    "its depths": [graph(depthField="d")],
    "no deeper than the first": [graph(maxDepth=0, depthField="d")],
    "maxDepth 1": [graph(maxDepth=1, depthField="d")],
    "maxDepth a decimal": [graph(maxDepth=Decimal128("1"), depthField="d.e")],
    "restricted": [graph(restrictSearchWithMatch={"_id": {"$gt": 2}})],
    "restricted by an expression": [graph(restrictSearchWithMatch={"$expr": {"$gt": ["$_id", 3]}})],
    "a view": [graph(source="view")],
    "no collection": [graph(source="nothing")],
    "documents with no _id": [graph(source="no_ids")],
    "none found with no _id": [graph(source="no_ids", startWith=77)],
    "through arrays": [
        graph(source="deep", startWith=3, connectFromField="c.d.e", connectToField="a.b")
    ],
    "documents as values": [
        graph(source="deep", startWith=3, connectFromField="c.d", connectToField="a")
    ],
    "from null": [graph(startWith=None)],
    "an error of the first value": [graph(startWith={"$divide": [1, 0]})],
    "an error of a document's": [graph(startWith={"$toInt": "$s"})],
    "unwound": [graph(), UNWIND],
    "unwound by an index": [
        graph(),
        {
            "$unwind": {
                "path": "$m",
                "preserveNullAndEmptyArrays": True,
                "includeArrayIndex": "i",
            }
        },
        {"$group": {"_id": "$_id", "m": {"$push": "$i"}}},
    ],
    "unwound and matched": [graph(), UNWIND, {"$match": {"m._id": {"$gt": 3}}}],
    "into a path": [graph(to="p.q"), {"$set": {"m": "$p.q", "p": 1}}],
    "over the start": [graph(to="s"), {"$project": {"m": "$s"}}],
    "in a $lookup": [
        {
            "$lookup": {
                "from": "seeds",
                "let": {"z": "$s"},
                "pipeline": [{"$match": {"_id": 1}}, graph(startWith="$$z"), UNWIND],
                "as": "m",
            }
        }
    ],
    "in a $facet": [{"$facet": {"m": [graph(), UNWIND]}}],
}


def _sets(answer: Any) -> Any:
    if answer[0] != "ok":
        return answer
    docs = [
        {**d, "m": sorted(d["m"], key=canonical)} if isinstance(d.get("m"), list) else d
        for d in answer[1]
    ]
    return ("ok", sorted(docs, key=canonical))


@pytest.mark.parametrize("pipeline", CASES.values(), ids=CASES)
def test_a_graph_lookup_finds_what_mongods_does(loaded: tuple[Any, Any], pipeline: list) -> None:
    same(*(_sets(mongo_answer(lambda db=db: list(db.seeds.aggregate(pipeline)))) for db in loaded))


def test_a_graph_lookup_compares_by_the_collation_but_for_the_ids(loaded: tuple[Any, Any]) -> None:
    pipeline = [{"$limit": 1}, graph(source="cased", startWith="q", connectFromField="none")]
    insensitive = {"locale": "en", "strength": 2}
    ours, theirs = (list(db.seeds.aggregate(pipeline, collation=insensitive)) for db in loaded)
    assert {d["_id"] for d in theirs[0]["m"]} == {"a", "A"}
    same(_sets(("ok", ours)), _sets(("ok", theirs)))


PATHS = (3, None, "", "a..b", ".a", "a.", "$a", "a.$b", {"db": "x"})
SPECS: list[dict[str, Any]] = [
    *({field: v} for field in ("connectFromField", "connectToField") for v in PATHS),
    *({field: v} for field in ("to", "depthField") for v in PATHS),
    *(
        {"maxDepth": v}
        for v in (-1, -1.5, -0.5, 1.5, 1e30, NAN, float("-inf"), None, "a", True, Int64(-(2**63)))
    ),
    *({"maxDepth": Decimal128(v)} for v in ("1.5", "NaN", "2")),
    {"maxDepth": "a", "zz": 1},
    {"zz": 1, "maxDepth": "a"},
    {"to": 3, "maxDepth": -1},
    {"maxDepth": -1, "depthField": 3},
    {"restrictSearchWithMatch": "a"},
]


@pytest.mark.parametrize("spec", SPECS, ids=str)
def test_what_a_graph_lookup_refuses(loaded: tuple[Any, Any], spec: dict[str, Any]) -> None:
    pipeline = [graph(**spec)]
    same(*(_sets(mongo_answer(lambda db=db: list(db.seeds.aggregate(pipeline)))) for db in loaded))
