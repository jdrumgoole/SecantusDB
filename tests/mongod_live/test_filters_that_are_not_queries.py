"""The filters that are not a query's, against mongod 8.2.11: a collection's
validator, an index's `partialFilterExpression` and a change stream's `$match`.

Each was checked by a list of operators of its own, so what a query takes one
of them refused (`$ref` as a field), and what mongod refuses one of them
stored: a validator with an operator or a variable that does not exist then
failed the writes that met it.
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import SON
from pymongo.errors import WriteError

from tests.mongod_live.conftest import mongo_answer, same

REF = SON([("$ref", "x"), ("$id", 1)])
DOCS: list[dict] = [
    {"_id": 1, "a": 1, "b": REF},
    {"_id": 2, "a": 1, "b": 2},
    {"_id": 3, "a": 2, "b": [REF, 3]},
    {"_id": 4},
]

REFERENCES: list[dict] = [
    REF,
    {"$ref": "x"},
    {"$id": 1},
    {"$db": "z"},
    {"$ref": {"$in": ["x"]}},
    {"b": REF},
    {"b": {"$eq": REF}},
    {"b": {"$ne": REF}},
    {"b": {"$in": [REF]}},
    {"b": SON([("$gt", 1), ("$ref", "x"), ("$id", 1)])},
    {"b": {"$ref": "x"}},
    {"b.$ref": "x"},
    {"b": {"$elemMatch": {"$ref": "x"}}},
    {"b": {"$not": {"$elemMatch": {"$ref": "x"}}}},
    {"$or": [{"$ref": "x"}, {"b": 2}]},
    {"$or": [{"b": REF}, {"b": 2}]},
    {"$nor": [{"$ref": "x"}]},
    {"$nor": [{"b": REF}]},
    {"$and": [{"a": 1}, {"$ref": "x"}]},
    SON([("a", 1), ("b", REF)]),
]

OTHERS: list[dict] = [
    {"a": {"$foo": 1}},
    {"$foo": 1},
    {"$and": 5},
    {"$and": []},
    {"$and": [1]},
    {"a": {"$in": 3}},
    {"a": {"$mod": [0, 1]}},
    {"a": {"$not": 3}},
    {"a": {"$regex": "("}},
    {"a": SON([("$gt", 1), ("y", 1)])},
    {"a": SON([("y", 1), ("$gt", 1)])},
    {"a": {"$near": [1, 1]}},
    {"a": {"$elemMatch": {"$foo": 1}}},
    {"a": {"$elemMatch": {"$jsonSchema": {}}}},
    {"$comment": "x"},
    {"$alwaysTrue": 1},
    {"$text": {"$search": "x"}},
    {"$where": "1"},
    {"$jsonSchema": {}},
    {"$jsonSchema": {"foo": 1}},
    {"$expr": True},
    {"$expr": {"$foo": 1}},
]

# What a partial index does not take, and how mongod prints it.
UNSUPPORTED: list[dict] = [
    *(
        {"b": {"$elemMatch": inner}}
        for inner in [
            {},
            {"c": 1},
            {"c": 1, "d": 2},
            {"c": None},
            {"c": {"$in": [1, 2]}},
            {"c": {"$gt": 1, "$lt": 3}},
            {"c": {"$ne": 1}},
            {"c": {"$not": {"$gt": 1}}},
            {"c": {"$exists": True}},
            {"c": {"$elemMatch": {"d": 1}}},
            {"c": {"$elemMatch": {"$gt": 1}}},
            {"$gt": 1, "$lt": 5},
            {"$in": [1]},
            {"$not": {"$gt": 1}},
            {"$or": [{"c": 1}, {"d": 1}]},
            {"$and": [{"c": 1}]},
            {"$nor": [{"c": 1}]},
        ]
    ),
    *(
        {"b": {"$not": inner}}
        for inner in [
            {"$gt": 1},
            {"$gt": 1, "$lt": 2},
            {"$in": [1, 2]},
            {"$exists": True},
            {"$eq": REF},
            {"$elemMatch": {"c": 1, "d": 1}},
            {"$elemMatch": {"$gt": 1}},
        ]
    ),
    {"$nor": [{"b": 1}, {"c": {"$gt": 1}}]},
    {"$nor": [{"b": 1, "c": 2}]},
    {"$alwaysFalse": 1},
    {"a": 1, "$alwaysTrue": 1},
    {"$sampleRate": 0.0},
    {"$sampleRate": 0.5},
    {"$sampleRate": 1},
    {"b": {"$size": 2}},
    {"b": {"$mod": [2, 1]}},
    {"b": {"$exists": False}},
]

# What a validator's expressions may not hold.
EXPRESSIONS: list[dict] = [
    {"$expr": {"$rand": {}}},
    {"$expr": {"$gt": [{"$rand": {}}, 1]}},
    {"$expr": {"$eq": [{"$literal": {"$rand": {}}}, 1]}},
    {"$expr": {"$function": {"body": "x", "args": [], "lang": "js"}}},
    {"$expr": "$$missing"},
    {"$expr": "$$NOW"},
    {"$expr": {"$let": {"vars": {"x": 1}, "in": "$$x"}}},
    {"$expr": {"$dateFromString": {}}},
    {"$sampleRate": 0},
    {"$sampleRate": 0.0},
    {"$sampleRate": 0.5},
    {"$sampleRate": 1},
    {"$or": [{"a": 1}, {"$sampleRate": 0.5}]},
    {"$or": [{"a": 1}, {"$sampleRate": 0}]},
    {"$nor": [{"a": 1}, {"$sampleRate": 1}]},
    {"$or": [{"$expr": True}, {"$expr": {"$foo": 1}}]},
    SON([("a", {"$foo": 1}), ("$expr", {"$foo": 2})]),
    SON([("$expr", {"$foo": 2}), ("a", {"$foo": 1})]),
]


def _write(coll: Any, doc: dict) -> Any:
    """The `_id` written, or the refusal with what it says of the validator."""
    try:
        return coll.insert_one(dict(doc)).inserted_id
    except WriteError as e:
        return e.details


@pytest.mark.parametrize("command", ["create", "collMod"])
def test_a_validator_is_parsed_as_a_query(rust_mongo: Any, mongod: Any, command: str) -> None:
    """What is stored, and what each document it refuses is told."""

    def answers(client: Any) -> list:
        db = client["mongod_live_filters"]
        out = []
        for v in [*REFERENCES, *OTHERS, *EXPRESSIONS]:
            db.drop_collection("c")
            if command == "collMod":
                db.create_collection("c")
            made = mongo_answer(lambda v=v: db.command(command, "c", validator=v)["ok"])
            stored = [c.get("options") for c in db.list_collections(filter={"name": "c"})]
            wrote = [_write(db.c, d) for d in DOCS]
            out.append((v, made, stored, wrote))
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


def test_a_partial_filter_is_parsed_as_a_query(rust_mongo: Any, mongod: Any) -> None:
    """The refusal, or which documents the index holds."""

    def answers(client: Any) -> list:
        coll = client["mongod_live_filters"]["c"]
        out = []
        for f in [*REFERENCES, *OTHERS, *UNSUPPORTED]:
            coll.drop()
            coll.insert_many([dict(d) for d in DOCS])
            made = mongo_answer(
                lambda f=f: coll.create_index("a", name="a_1", partialFilterExpression=f)
            )
            listed = [ix for ix in coll.list_indexes() if ix["name"] == "a_1"]
            keys = coll.database.command("validate", "c")["keysPerIndex"]
            out.append((f, made, listed, keys))
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)


def test_a_change_streams_match_is_parsed_as_a_query(rust_mongo: Any, mongod_rs: Any) -> None:
    """Refused as the stream opens, or the events it lets through."""

    def answers(client: Any) -> list:
        coll = client["mongod_live_filters"]["c"]
        coll.drop()
        coll.insert_one({"_id": 0})
        with coll.watch([]) as stream:
            coll.insert_many([dict(d) for d in DOCS])
            start = stream.next()["_id"]
        out = []
        for f in [*REFERENCES, *OTHERS]:

            def seen(f: dict = f) -> list:
                keys, quiet = [], 0
                stages = [{"$match": f}]
                with coll.watch(stages, resume_after=start, max_await_time_ms=50) as stream:
                    while quiet < 2:
                        event = stream.try_next()
                        if event is None:
                            quiet += 1
                        else:
                            keys.append(event["documentKey"])
                return keys

            out.append((f, mongo_answer(seen)))
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod_rs), strict=True):
        same(ours, theirs)
