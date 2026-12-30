"""A `$sort` that spills returns whole documents, whatever stage made them.

The sort kept, of each document, only the fields the pipeline reads of the
COLLECTION's documents. Behind a stage that makes documents of its own -- a
`$group`, a `$replaceRoot`, a `$facet` -- those are other fields, so a sort
over its memory budget (100 MB) and run with `allowDiskUse` (the default)
returned `{}` for each group, and a stage after it read nothing: no error,
only the data gone. Every case runs unspilled and spilled on both servers.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_aggregation_memory import knob

SORT = "internalQueryMaxBlockingSortMemoryUsageBytes"
GROUP = {"$group": {"_id": "$b", "k": {"$first": "$a"}}}

BEFORE = {
    "group": [GROUP],
    "group, project": [GROUP, {"$project": {"k": 1}}],
    "group, set": [GROUP, {"$set": {"y": 1}}],
    "group, group": [
        {"$group": {"_id": "$b", "k": {"$sum": 1}}},
        {"$group": {"_id": "$_id", "k": {"$max": "$k"}}},
    ],
    "facet, unwind": [{"$facet": {"x": [GROUP, {"$sort": {"_id": 1}}]}}, {"$unwind": "$x"}],
    "sortByCount": [{"$sortByCount": "$b"}],
    "bucket": [
        {
            "$bucket": {
                "groupBy": "$b",
                "boundaries": [0, 20, 60],
                "output": {"k": {"$sum": 1}, "v": {"$push": "$a"}},
            }
        }
    ],
    "replaceRoot": [{"$replaceRoot": {"newRoot": {"_id": "$_id", "k": "$b", "w": "$a"}}}],
    "project": [{"$project": {"k": {"$add": ["$b", 1]}, "q": "$a"}}],
    "set": [{"$set": {"z": "$b", "k": "$a"}}],
    "set of a nested field": [{"$set": {"o.q": "$b"}}],
    "unwind with an index": [{"$unwind": {"path": "$arr", "includeArrayIndex": "ix"}}],
    "lookup": [{"$lookup": {"from": "d", "localField": "b", "foreignField": "_id", "as": "j"}}],
}

AFTER = {
    "nothing": [],
    "project": [{"$project": {"k": 1, "z": 1, "ix": 1, "o": 1, "j": 1, "x": 1}}],
    "group": [{"$group": {"_id": None, "k": {"$push": "$k"}, "all": {"$push": "$$ROOT"}}}],
    "limit": [{"$limit": 7}],
}


@pytest.mark.parametrize("engine", ["sbe", "classic"])
@pytest.mark.parametrize("before", BEFORE)
def test_a_spilled_sort_keeps_every_field(
    rust_mongo: Any, mongod: Any, before: str, engine: str
) -> None:
    def run(client: Any) -> dict:
        client.drop_database("spilled_sort_fields")
        db = client.spilled_sort_fields
        db.c.insert_many(
            [
                {"_id": i, "b": i * 7 % 50, "a": "x" * (i % 9), "arr": [i, i + 1], "o": {"p": i}}
                for i in range(50)
            ]
        )
        db.d.insert_many([{"_id": i, "n": i + 1} for i in range(60)])
        out = {}
        # A `$redact` in front keeps the whole pipeline out of SBE.
        ahead = [{"$redact": "$$KEEP"}] if engine == "classic" else []
        for after, stages in AFTER.items():
            pipeline = [*ahead, *BEFORE[before], {"$sort": {"k": 1, "_id": 1}}, *stages]
            whole = list(db.c.aggregate(pipeline))
            with knob(client, SORT, 1000):
                spilled = list(db.c.aggregate(pipeline, allowDiskUse=True))
            # What a sort returns does not depend on whether it spilled.
            if before != "facet, unwind":  # (every key there is equal)
                assert spilled == whole, after
            out[after] = spilled
        return out

    same(run(rust_mongo), run(mongod))
