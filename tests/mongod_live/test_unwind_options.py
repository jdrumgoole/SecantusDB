"""`$unwind`'s options: what they accept, and what an index's name writes."""

from typing import Any

import bson
import pymongo
import pytest

from tests.mongod_live.conftest import same

DOCS = [
    {"_id": 1, "a": [7, 8]},
    {"_id": 2, "a": [], "b": 5},
    {"_id": 3, "a": 5, "b": [1, {"i": 2}]},
    {"_id": 4, "b": None},
    {"_id": 5, "a": [3], "b": 5},
    {"_id": 6, "a": [3], "b": [{"i": 2}, 4]},
    {"_id": 7, "a": [3], "b": {"i": 2, "z": 1}},
    {"_id": 8, "b": {"a": [1, [2]]}},
    {"_id": 9, "a": [3], "b": {"c": 4}},
    {"_id": 10, "a": []},
    {"_id": 11, "a": [None, {"a": [1], "0": 2}]},
]
VALUES = [
    "",
    "a",
    "$",
    "$$",
    "$a",
    "$a.",
    "$.a",
    "$a..b",
    "$a.$b",
    "$$a",
    "$$ROOT",
    "$$ROOT.a",
    "$$CURRENT.a",
    "$a.0",
    "$b.0",
    "$b.1.i",
    "$a.a",
    "$_id",
    "b.",
    ".b",
    "b..i",
    "b.$i",
    5,
    None,
    {},
    [],
    True,
]
SPECS: list[Any] = [
    *VALUES,
    *({"path": v} for v in VALUES),
    *({"path": v, "preserveNullAndEmptyArrays": True} for v in VALUES),
    *({"path": "$a", "includeArrayIndex": v} for v in VALUES),
    *({"path": "$a", "preserveNullAndEmptyArrays": v} for v in VALUES),
    *(
        {"path": path, "includeArrayIndex": index, "preserveNullAndEmptyArrays": keep}
        for path in ("$a", "$b", "$b.a")
        for index in ("i", "_id", "a", "b", "b.a", "b.i", "b.c.d", "b.a.x", "a.k", "a.0")
        for keep in (False, True)
    ),
    "a\x00ff",
    "$a\x00ff",
    {"path": "$a..\x00", "includeArrayIndex": "b\x00ff"},
    {"path": "$a", "includeArrayIndex": "b\x00ff"},
    {"path": "$a", "includeArrayIndex": "$b\x00ff"},
    {"path": "$a\x00", "x": 1},
    {"path": "$a..", "includeArrayIndex": ""},
    {"includeArrayIndex": "b.", "path": "$a."},
    {"includeArrayIndex": "b.", "path": "a"},
    {"includeArrayIndex": "b."},
    {"path": "$a", "x": 1, "includeArrayIndex": ""},
    {"path": "$a", "includeArrayIndex": "", "x": 1},
    {"path": "$a.", "x": 1},
    {"path": 5, "x": 1},
    {"x": 1, "path": 5},
    {"preserveNullAndEmptyArrays": 1, "path": "$a."},
    {"path": "$a.", "preserveNullAndEmptyArrays": 1},
]


@pytest.mark.parametrize("after", [[], [{"$match": {"b.i": 0}}], [{"$sort": {"i": -1, "_id": 1}}]])
def test_unwind_takes_what_mongod_takes(rust_mongo: Any, mongod: Any, after: list) -> None:
    def answers(client: Any) -> list:
        client.drop_database("unwind_options")
        coll = client.unwind_options.c
        coll.insert_many(DOCS)
        out = []
        for spec in SPECS:
            try:
                found = coll.aggregate([{"$unwind": spec}, *after])
                # The bytes, so that an index of another number type shows.
                out.append([spec, [bson.encode(d).hex() for d in found]])
            except pymongo.errors.OperationFailure as e:
                out.append([spec, e.code, (e.details or {})["errmsg"]])
        return out

    for ours, theirs in zip(answers(rust_mongo), answers(mongod), strict=True):
        same(ours, theirs)
