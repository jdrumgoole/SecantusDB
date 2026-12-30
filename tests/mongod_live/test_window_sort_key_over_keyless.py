"""A `$setWindowFields` that sorts gives its documents a sort key.

Over documents that had none -- a `$group`'s, a `$facet`'s, or any behind a
`$redact`, which keeps mongod from being asked for the key ahead of it --
`{$meta: "sortKey"}` behind the window was missing, where mongod gives the
key of the window's `sortBy`. A `$group` behind the window ends it again.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import mongo_answer, same

GROUP = {"$group": {"_id": "$_id", "a": {"$max": "$a"}, "b": {"$max": "$b"}}}
WINDOW = {"$setWindowFields": {"sortBy": {"b": 1}, "output": {"r": {"$rank": {}}}}}
KEY = {"$project": {"k": {"$meta": "sortKey"}}}

AHEAD = {
    "nothing": [],
    "redact": [{"$redact": "$$KEEP"}],
    "group": [GROUP],
    "sortByCount": [{"$sortByCount": "$b"}, {"$set": {"b": "$_id"}}],
    "facet": [
        {"$facet": {"x": [{"$match": {}}]}},
        {"$unwind": "$x"},
        {"$replaceRoot": {"newRoot": "$x"}},
    ],
}
BEHIND = {
    "project": [KEY],
    "sort": [{"$sort": {"a": -1, "_id": 1}}, KEY],
    "set": [{"$set": {"k": {"$meta": "sortKey"}}}],
    "group": [{"$group": {"_id": None, "k": {"$push": {"$meta": "sortKey"}}}}],
    "a new document": [GROUP, KEY, {"$sort": {"_id": 1}}],
}


@pytest.mark.parametrize("ahead", AHEAD)
def test_a_window_gives_a_key(rust_mongo: Any, mongod: Any, ahead: str) -> None:
    def run(client: Any) -> dict:
        client.drop_database("window_sort_key")
        coll = client.window_sort_key.c
        coll.insert_many([{"_id": i, "a": i % 3, "b": i * 3 % 7} for i in range(7)])
        return {
            behind: mongo_answer(
                lambda stages=stages: list(coll.aggregate([*AHEAD[ahead], WINDOW, *stages]))
            )
            for behind, stages in BEHIND.items()
        }

    same(run(rust_mongo), run(mongod))
