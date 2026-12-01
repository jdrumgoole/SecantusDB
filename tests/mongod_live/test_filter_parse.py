"""mongod 8.2 parses a command's whole filter before it reads anything, so a
bad argument is refused over an empty or missing collection, behind a clause
that decides the match, inside a sub-pipeline, and by `explain`. The Rust
server met most of them only as its matcher evaluated them against a
document, so an update or a delete could accept an invalid filter (RM-911,
measured 8.2.11 on 2026-12-01)."""

from __future__ import annotations

from typing import Any

import pytest
from bson import Regex
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same

NO_TYPE = {"$type": []}

FILTERS: list[dict[str, Any]] = [
    {"a": {"$size": -1}},
    {"a": {"$type": ["int", "zz"]}},
    {"a": {"$mod": [0, 1]}},
    {"a": {"$in": [1, Regex("(")]}},
    {"a": {"$bitsAllSet": -1}},
    {"a": {"$geoWithin": {"$box": [[0, 0]]}}},
    {"z": 1, "a": NO_TYPE},
    {"$or": [{"a": [1]}, {"a": NO_TYPE}]},
    {"a": {"$not": {"$gt": 5, "$size": -1}}},
    {"a": {"$elemMatch": {"b": NO_TYPE}}},
    {"a": {"$all": [1, Regex("(")]}},
    {"a": {"$all": [{"$elemMatch": {"b": NO_TYPE}}]}},
    # The first problem in the filter's order is the one named.
    {"a": {"$size": -1, "$options": "i"}},
    {"a": {"$size": -1}, "$foo": 1},
    {"a": {"$size": -1}, "$expr": {"$nope": 1}},
    {"$expr": {"$nope": 1}, "a": {"$size": -1}},
    # Filters that parse.
    {"a": {"$regex": "x", "$options": "i"}},
    {"a": {"$all": []}},
    {"a": {"$elemMatch": {}}},
    {"a": {"$eq": NO_TYPE}},
    {"a": {"$ref": "c", "$id": 1}},
]


def _commands(f: dict[str, Any]) -> list[dict[str, Any]]:
    match = [{"$match": f}]
    out: list[dict[str, Any]] = []
    for c in ("c", "empty", "missing"):
        out += [
            {"find": c, "filter": f},
            {"aggregate": c, "pipeline": match, "cursor": {}},
            {"count": c, "query": f},
            {"distinct": c, "key": "a", "query": f},
            {"delete": c, "deletes": [{"q": f, "limit": 1}]},
            {"update": c, "updates": [{"q": f, "u": {"$set": {"u": 1}}}]},
            {"findAndModify": c, "query": f, "update": {"$set": {"u": 1}}},
        ]
    for stage in (
        {"$facet": {"x": match}},
        {"$lookup": {"from": "c", "pipeline": match, "as": "o"}},
        {"$unionWith": {"coll": "c", "pipeline": match}},
    ):
        out.append({"aggregate": "empty", "pipeline": [stage], "cursor": {}})
    return out


def _answers(client: Any, f: dict[str, Any]) -> list[Any]:
    client.drop_database("filter_parse")
    db = client.filter_parse
    db.create_collection("empty")
    db.c.insert_one({"_id": 1, "a": [1]})
    out: list[Any] = []
    # Every explain first: none of them writes.
    for explained in (True, False):
        for cmd in _commands(f):
            try:
                if explained:
                    reply = db.command("explain", cmd, verbosity="queryPlanner")
                else:
                    reply = db.command(cmd)
                errors = reply.get("writeErrors", [])
                answer: Any = [[e["code"], e["errmsg"]] for e in errors]
            except OperationFailure as e:
                answer = [e.code, (e.details or {}).get("errmsg")]
            out.append([explained, next(iter(cmd.items())), answer])
    return out


@pytest.mark.parametrize("f", FILTERS, ids=str)
def test_a_filter_is_parsed_whole_before_anything_is_read(
    rust_mongo: Any, mongod: Any, f: dict[str, Any]
) -> None:
    same(_answers(rust_mongo, f), _answers(mongod, f))
