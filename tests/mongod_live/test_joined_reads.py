"""What ``$lookup`` and ``$graphLookup`` find in the collection they join, and
what those reads examine, compared with mongod (measured 8.2.11,
2027-01-01). The profiler shows the counts."""

from __future__ import annotations

from typing import Any

import bson
import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_command_options import _raw


def _seed(client: Any, name: str) -> Any:
    client.drop_database(name)
    db = client[name]
    db.o.insert_many(
        [
            {"_id": 0, "k": 1, "arr": [1, 2, 9]},
            {"_id": 1, "k": 2, "arr": []},
            {"_id": 2, "k": 7},
            {"_id": 3, "arr": [1]},
            {"_id": 4, "k": "x", "arr": 3},
        ]
    )
    db.f.insert_many(
        [
            {"_id": i, "b": i % 4, "n": i % 4, "h": i % 4, "c": i % 3, "m": [i % 2, i % 3]}
            for i in range(12)
        ]
    )
    db.f.create_index("b")
    db.f.create_index([("h", "hashed")])
    db.f.create_index("m")
    db.f.create_index([("b", 1), ("c", 1)])
    db.command("create", "fv", viewOn="f", pipeline=[{"$match": {"b": 1}}])
    db.command("create", "e")
    return db


def _lookup(frm: str, local: str = "", foreign: str = "", **more: Any) -> dict[str, Any]:
    on = {"localField": local, "foreignField": foreign} if local else {}
    return {"$lookup": {"from": frm, **on, "as": "q", **more}}


def _graph(**more: Any) -> dict[str, Any]:
    spec = {"from": "f", "startWith": "$k", "connectFromField": "c", "connectToField": "b"}
    return {"$graphLookup": {**spec, "as": "q", **more}}


def _expr(e: Any) -> dict[str, Any]:
    return {"$match": {"$expr": e}}


_EQ_B = _expr({"$eq": ["$b", "$$z"]})
_LET = {"let": {"z": "$k"}}

_ORDER: dict[str, Any] = {"$sort": {"_id": 1}}
JOINS: dict[str, list[dict[str, Any]]] = {
    "index": [_lookup("f", "k", "b")],
    "no index": [_lookup("f", "k", "n")],
    "hashed index": [_lookup("f", "k", "h")],
    "multikey index": [_lookup("f", "k", "m")],
    "_id": [_lookup("f", "k", "_id")],
    "array on no index": [_lookup("f", "arr", "n")],
    "empty collection": [_lookup("e", "k", "b")],
    "join and a match": [_lookup("f", "k", "b", pipeline=[{"$match": {"c": 1}}])],
    "scanned join and a match": [_lookup("f", "k", "n", pipeline=[{"$match": {"c": 1}}])],
    "join and a limit": [_lookup("f", "k", "b", pipeline=[{"$limit": 1}])],
    "whole collection": [_lookup("f", pipeline=[])],
    "the same query": [_lookup("f", pipeline=[{"$match": {"b": 1}}])],
    "the same sorted": [_lookup("f", pipeline=[{"$sort": {"n": 1, "_id": 1}}, {"$limit": 2}])],
    "the same limited": [_lookup("f", pipeline=[{"$limit": 2}])],
    "variable on an index": [_lookup("f", **_LET, pipeline=[_EQ_B])],
    "variable on no index": [_lookup("f", **_LET, pipeline=[_expr({"$eq": ["$n", "$$z"]})])],
    # mongod joins the two into one `$match`, so each document reads anew.
    "variable in the second match": [
        _lookup("f", **_LET, pipeline=[{"$match": {"b": 1}}, _expr({"$eq": ["$c", "$$z"]})])
    ],
    "variable in a later stage": [_lookup("f", **_LET, pipeline=[{"$addFields": {"w": "$$z"}}])],
    "view": [_lookup("fv", "k", "b")],
    "nested": [
        _lookup(
            "f",
            "k",
            "b",
            pipeline=[
                {"$lookup": {"from": "f", "localField": "c", "foreignField": "b", "as": "r"}}
            ],
        )
    ],
    "two": [
        _lookup("f", "k", "b"),
        {"$lookup": {"from": "f", "localField": "k", "foreignField": "n", "as": "r"}},
    ],
    "unwound": [_lookup("f", "k", "b"), {"$unwind": "$q"}],
    "unwound and matched": [_lookup("f", "k", "b"), {"$unwind": "$q"}, {"$match": {"q.c": 1}}],
    "limited after": [_lookup("f", "k", "b"), {"$limit": 2}],
    "graph": [_graph()],
    "graph of one depth": [_graph(maxDepth=0)],
    "graph on no index": [_graph(connectToField="n")],
    "graph restricted": [_graph(restrictSearchWithMatch={"c": 1})],
    "graph of a missing collection": [_graph(**{"from": "missing"})],
    "union": [{"$unionWith": {"coll": "f", "pipeline": [{"$match": {"b": 1}}]}}],
    "union of a join": [{"$unionWith": {"coll": "o", "pipeline": [_lookup("f", "k", "b")]}}],
    "union of a scanned join": [
        {"$unionWith": {"coll": "o", "pipeline": [_lookup("f", "k", "n")]}}
    ],
    "union of a group": [
        {"$unionWith": {"coll": "f", "pipeline": [{"$group": {"_id": "$n"}}, _ORDER]}}
    ],
    "union of a count": [{"$unionWith": {"coll": "f", "pipeline": [{"$count": "n"}]}}],
    "union of a grouped join": [
        {
            "$unionWith": {
                "coll": "o",
                "pipeline": [_lookup("f", "k", "b"), {"$group": {"_id": "$k"}}, _ORDER],
            }
        }
    ],
}
FACETS: dict[str, list[dict[str, Any]]] = {
    "index": [_lookup("f", "k", "b")],
    "no index": [_lookup("f", "k", "n")],
    "match": [{"$match": {"_id": {"$gte": 0}}}],
    "limit": [{"$limit": 1}],
    "far limit": [{"$limit": 99}],
    "join and limit": [_lookup("f", "k", "b"), {"$limit": 2}],
    "join and sort": [_lookup("f", "k", "b"), {"$sort": {"k": 1}}],
    "graph": [_graph(connectFromField="none")],
}


def _settle(value: Any) -> None:
    """mongod returns what a `$graphLookup` found in no order of its own."""
    if isinstance(value, dict):
        if isinstance(value.get("q"), list):
            value["q"].sort(key=lambda d: repr(d.get("_id")))
        value = list(value.values())
    if isinstance(value, list):
        for inner in value:
            _settle(inner)


def _examined(db: Any, coll: str) -> tuple[int, int]:
    """What the last operation on ``coll`` examined, from its profile entry."""
    last = db["system.profile"].find_one({"ns": f"{db.name}.{coll}"}, sort=[("$natural", -1)])
    return last.get("keysExamined", 0), last.get("docsExamined", 0)


def _ran(client: Any, db: Any, command: dict[str, Any]) -> Any:
    db.command("profile", 2)
    with _raw(client) as send:
        reply = send(command, db.name)
    if isinstance(reply, list):
        return reply
    docs = reply["cursor"]["firstBatch"]
    examined = _examined(db, command["aggregate"])
    if "$graphLookup" in repr(command):
        _settle(docs)
    return docs, *examined


def _aggregate(coll: str, pipeline: list[dict[str, Any]], **more: Any) -> dict[str, Any]:
    return {"aggregate": coll, "pipeline": pipeline, "cursor": {}, **more}


def _compare(rust_mongo: Any, mongod: Any, name: str, command: dict[str, Any]) -> None:
    def ran(client: Any) -> Any:
        return _ran(client, _seed(client, name), command)

    same(ran(rust_mongo), ran(mongod))


@pytest.mark.parametrize("shape", list(JOINS))
def test_a_join_finds_and_examines_what_mongod_does(
    rust_mongo: Any, mongod: Any, shape: str
) -> None:
    _compare(rust_mongo, mongod, "joined", _aggregate("o", JOINS[shape]))


@pytest.mark.parametrize("second", ["", *FACETS])
@pytest.mark.parametrize("first", list(FACETS))
def test_a_facet_counts_its_joins_once_for_each_pass(
    rust_mongo: Any, mongod: Any, first: str, second: str
) -> None:
    """mongod stops a facet where its buffer ends until the others have read
    it, and adds up what all of them examined after each such pass."""
    facets = {"a": FACETS[first], **({"b": FACETS[second]} if second else {})}
    _compare(rust_mongo, mongod, "facets", _aggregate("o", [{"$facet": facets}]))


@pytest.mark.parametrize("shape", ["index", "no index", "same", "variable", "graph"])
def test_a_later_batch_counts_what_it_reads(rust_mongo: Any, mongod: Any, shape: str) -> None:
    """A join that reads its collection once has read it in the first batch."""
    pipeline = {
        "index": [_lookup("f", "k", "b")],
        "no index": [_lookup("f", "k", "n")],
        "same": [_lookup("f", pipeline=[{"$match": {"b": 1}}])],
        "variable": [_lookup("f", **_LET, pipeline=[_EQ_B])],
        "graph": [_graph(connectFromField="none")],
    }[shape]

    def uses(db: Any) -> dict[str, int]:
        found = {i["name"]: i["accesses"]["ops"] for i in db.f.aggregate([{"$indexStats": {}}])}
        return dict(sorted(found.items()))

    def ran(client: Any) -> Any:
        db = _seed(client, "batches")
        db.many.insert_many([{"_id": i, "k": i % 4} for i in range(1200)])
        before = uses(db)
        command = _aggregate("many", pipeline)
        db.command("profile", 2)
        examined = []
        with _raw(client) as send:
            reply = send({**command, "cursor": {"batchSize": 500}}, db.name)["cursor"]
            while True:
                examined.append(_examined(db, "many"))
                if not reply["id"]:
                    break
                more = {"getMore": reply["id"], "collection": "many", "batchSize": 500}
                reply = send(more, db.name)["cursor"]
        if shape == "graph":
            # mongod reads ahead by batch; the sum is what the join cost.
            examined = [tuple(sum(e) for e in zip(*examined, strict=True))]
        after = uses(db)
        return examined, {name: after[name] - before[name] for name in after}

    same(ran(rust_mongo), ran(mongod))


_GRAPH = [
    {"_id": 0, "to": 1, "fr": [2, 3]},
    {"_id": 1, "to": 2, "fr": None},
    {"_id": 2, "to": 3},
    {"_id": 3, "to": None, "fr": 5},
    {"_id": 4, "to": [5, 6], "fr": {"x": 7}},
    {"_id": 5, "to": {"x": 7}, "fr": [{"y": 8}, {"y": 9}]},
    {"_id": 6, "fr": 1},
    {"_id": 7, "to": 8, "n": {"to": 8}},
    {"_id": 8, "to": 9, "n": [{"to": 9}, {"to": 10}]},
    {"_id": 9, "to": 10, "fr": []},
    {"_id": 10, "to": "a", "fr": "b"},
    {"_id": 11, "to": "B", "fr": "a"},
    {"_id": 12, "to": 2.0},
    {"_id": 13, "to": [[5]]},
    {"_id": 14, "to": [None]},
    {"_id": 15, "to": []},
]
_STARTS = [1, None, "-", [], [1, 8], [None], 5, "a", {"x": 7}, [[5]], [5, 5.0], 10]


@pytest.mark.parametrize("collation", [{}, {"collation": {"locale": "en", "strength": 1}}])
@pytest.mark.parametrize("connect_to", ["to", "n.to", "to.x", "missing"])
@pytest.mark.parametrize("connect_from", ["fr", "fr.y", "fr.x", "n.to"])
def test_a_graph_lookup_walks_as_mongod_does(
    rust_mongo: Any, mongod: Any, connect_from: str, connect_to: str, collation: dict[str, Any]
) -> None:
    """A start with no value finds nothing (null finds null); a value is
    compared with what is inside arrays; a depth searches only for values no
    search has found."""
    found = []
    for client in (rust_mongo, mongod):
        client.drop_database("walks")
        db = client["walks"]
        db.g.insert_many(_GRAPH)
        db.s.insert_many(
            [{"_id": i, **({} if s == "-" else {"s": s})} for i, s in enumerate(_STARTS)]
        )
        answers = []
        for start in ("$s", ["$s", "$missing"], "$$REMOVE", {"$literal": [1, 8]}):
            for more in ({"depthField": "d"}, {"restrictSearchWithMatch": {"to": {"$ne": 3}}}):
                spec = {
                    "from": "g",
                    "startWith": start,
                    "connectFromField": connect_from,
                    "connectToField": connect_to,
                }
                stage = _graph(**spec, **more)
                answers.append(_ran(client, db, _aggregate("s", [stage], **collation)))
        found.append(answers)
    same(*found)


@pytest.mark.parametrize("field", ["depth", "x", "x.y", "a.b", "_id.d", "q.r"])
def test_a_depth_field_is_a_path(rust_mongo: Any, mongod: Any, field: str) -> None:
    """With no `maxDepth` a walk goes on to its end, however far that is."""

    def ran(client: Any) -> Any:
        client.drop_database("chain")
        db = client["chain"]
        db.g.insert_many(
            [{"_id": i, "to": i, "fr": i + 1, "x": {"z": 1}, "a": [{"b": 1}]} for i in range(150)]
        )
        db.s.insert_one({"_id": 0, "s": 0})
        spec = {"from": "g", "startWith": "$s", "connectFromField": "fr", "connectToField": "to"}
        stage = _graph(**spec, depthField=field)
        with _raw(client) as send:
            reply = send(_aggregate("s", [stage]), db.name)
        return sorted(reply["cursor"]["firstBatch"][0]["q"], key=lambda d: d["to"])

    assert len(ran(mongod)) == 150
    same(ran(rust_mongo), ran(mongod))


def test_an_array_joins_what_each_of_its_values_does(rust_mongo: Any, mongod: Any) -> None:
    """mongod seeks the values in no order of its own, so this compares them
    sorted."""
    pipeline = [_lookup("f", "arr", "b")]

    def ran(client: Any) -> Any:
        docs, *examined = _ran(client, _seed(client, "arrays"), _aggregate("o", pipeline))
        _settle(docs)
        return docs, examined

    same(ran(rust_mongo), ran(mongod))


_DIVIDES = {"$expr": {"$divide": [1, {"$subtract": ["$b", "$b"]}]}}


@pytest.mark.parametrize("stage", ["lookup", "joined", "union", "graph"])
def test_an_error_met_while_plans_are_tried_says_so(
    rust_mongo: Any, mongod: Any, stage: str
) -> None:
    """Two indexes can serve the join, so mongod tries both plans."""
    pipeline = {
        "lookup": _lookup("f", pipeline=[{"$match": {"b": 1, **_DIVIDES}}]),
        "joined": _lookup("f", "k", "b", pipeline=[{"$match": _DIVIDES}]),
        "union": {"$unionWith": {"coll": "f", "pipeline": [{"$match": {"b": 1, **_DIVIDES}}]}},
        "graph": _graph(restrictSearchWithMatch=_DIVIDES),
    }[stage]
    _compare(rust_mongo, mongod, "tried", _aggregate("o", [pipeline]))


EQUAL_VALUES: dict[str, dict[str, Any]] = {
    "and": {"$and": [{"b": {"$in": [3, 3]}}, {"c": {"$in": [1, 1.0]}}]},
    "or": {"$or": [{"b": {"$in": [3, 3]}}, {"c": {"$in": [2, 2]}}]},
    "or of one field": {"$or": [{"b": {"$in": [3, 3]}}, {"b": 2}]},
    "nor": {"$nor": [{"b": {"$in": [3, 3]}}, {"c": 1}]},
    "nin": {"b": {"$nin": [3, 3]}, "c": 1},
    "contradiction": {"b": {"$in": [3, 3], "$ne": 3}},
    "elemMatch": {"m": {"$elemMatch": {"$in": [1, 1], "$gt": 0}}},
    "elemMatch of fields": {"m": {"$elemMatch": {"x": {"$in": [1, 1]}, "y": 1}}},
    "equal under a collation": {"$or": [{"k": {"$in": ["a", "A"]}}, {"c": 1}]},
    "equal regexes": {"n": {"$in": [bson.Regex("a"), bson.Regex("a")]}},
    "regexes as written": {"n": {"$in": [bson.Regex("b"), 3, bson.Regex("a"), 3]}},
    "regexes in an or": {"$or": [{"n": bson.Regex("b")}, {"n": bson.Regex("a")}]},
}


@pytest.mark.parametrize("collation", [{}, {"collation": {"locale": "en", "strength": 1}}])
@pytest.mark.parametrize("shape", list(EQUAL_VALUES))
def test_a_list_of_one_value_is_that_value(
    rust_mongo: Any, mongod: Any, shape: str, collation: dict[str, Any]
) -> None:
    """mongod reads an `$in` list's equal values once, and its regexes each as
    they were written."""

    def ran(client: Any) -> Any:
        db = _seed(client, "listed")
        find = {"find": "f", "filter": EQUAL_VALUES[shape], **collation}
        with _raw(client) as send:
            planner = send({"explain": find, "verbosity": "queryPlanner"}, db.name)["queryPlanner"]
            found = send(find, db.name)["cursor"]["firstBatch"]
        return planner["parsedQuery"], [d["_id"] for d in found]

    same(ran(rust_mongo), ran(mongod))


_BAD = {"$expr": {"$toInt": "x"}}
ERRORS: dict[str, dict[str, Any]] = {
    "start": _graph(startWith={"$toInt": "x"}),
    "start of a document": _graph(startWith={"$add": ["$arr", 1]}),
    "restriction": _graph(restrictSearchWithMatch=_BAD),
    "restriction of two": _graph(restrictSearchWithMatch={"c": 1, **_BAD}),
    "restriction of a document": _graph(
        restrictSearchWithMatch={"$expr": {"$divide": [1, {"$subtract": ["$b", "$b"]}]}}
    ),
    "lookup": _lookup("f", pipeline=[{"$match": _BAD}]),
    "lookup of two": _lookup("f", pipeline=[{"$match": {"c": 1, **_BAD}}]),
    "lookup in an or": _lookup("f", pipeline=[{"$match": {"$or": [{"c": 1}, _BAD]}}]),
    "match": {"$match": _BAD},
    "match of two": {"$match": {"c": 1, **_BAD}},
    "match in an and": {"$match": {"$and": [_BAD]}},
    "match in a nor of two": {"$match": {"$nor": [{"c": 1, **_BAD}, {"c": 2}]}},
}


@pytest.mark.parametrize("shape", list(ERRORS))
def test_an_expression_that_fails_says_where(rust_mongo: Any, mongod: Any, shape: str) -> None:
    """mongod's optimizer adds its prefix for each `$and`, `$or` and `$nor`
    around the expression, one of several clauses included."""
    _compare(rust_mongo, mongod, "failing", _aggregate("o", [ERRORS[shape]]))
