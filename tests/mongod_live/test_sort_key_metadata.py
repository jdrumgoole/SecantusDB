"""What each stage makes of a document's sort key, against a live mongod
(8.2.11, 2026-12-29).

`{$meta: "sortKey"}` is the key the query layer's `$sort` or a window's gave
the document, `[]` where nothing gave it one, and missing behind a stage that
makes documents of its own."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

KEY = {"$meta": "sortKey"}
READ = {"$project": {"k": KEY}}


def _sort(**by: int) -> dict[str, Any]:
    return {"$sort": by}


def _window(sort_by: Any = None, reads: Any = 1) -> dict[str, Any]:
    order = {} if sort_by is None else {"sortBy": sort_by}
    return {"$setWindowFields": {**order, "output": {"r": {"$push": reads}}}}


def _union(*stages: Any) -> dict[str, Any]:
    return {"$unionWith": {"coll": "c", "pipeline": list(stages)}}


DENSIFY = {"$densify": {"field": "a", "range": {"step": 1, "bounds": "full"}}}
HEADS: dict[str, list[dict[str, Any]]] = {
    "none": [{"$match": {}}],
    "limit": [{"$limit": 3}],
    "limit, sort": [{"$limit": 3}, _sort(b=-1)],
    "sort": [_sort(b=-1)],
    "sort, limit": [_sort(b=-1), {"$limit": 3}],
    "group, sort": [{"$group": {"_id": "$a", "a": {"$first": "$a"}}}, _sort(_id=1)],
    "window": [_window({"b": -1})],
    "densify": [DENSIFY],
    "inhibit": [{"$_internalInhibitOptimization": {}}],
}
READERS: dict[str, list[dict[str, Any]]] = {
    "densify": [DENSIFY, READ],
    "window": [_window(reads=KEY)],
    "sorting window": [_window({"a": 1}, KEY)],
    "internal window": [
        {"$_internalSetWindowFields": {"sortBy": {"a": 1}, "output": {"r": {"$push": KEY}}}}
    ],
    "group": [{"$group": {"_id": None, "r": {"$push": KEY}}}],
    "bucket": [
        {"$bucket": {"groupBy": "$a", "boundaries": [0, 10], "output": {"r": {"$push": KEY}}}}
    ],
    "bucketAuto": [
        {"$bucketAuto": {"groupBy": KEY, "buckets": 1, "output": {"r": {"$push": KEY}}}}
    ],
    "sortByCount": [{"$sortByCount": KEY}, _sort(_id=1)],
    "facet": [{"$facet": {"x": [READ], "y": [_sort(a=1), READ]}}],
    "window in a facet": [{"$facet": {"x": [_window({"b": -1}), READ], "y": [_window(reads=KEY)]}}],
    "sample": [{"$sample": {"size": 3}}, _sort(a=1), READ],
    "redact": [{"$redact": "$$KEEP"}, READ],
    "read by a redact": [
        {"$redact": {"$cond": [{"$eq": [{"$type": KEY}, "missing"]}, "$$KEEP", "$$PRUNE"]}},
        {"$project": {"a": 1}},
    ],
    "score": [{"$score": {"score": "$a"}}, READ],
    "score details": [{"$score": {"score": "$a", "scoreDetails": True}}, READ],
    "fill": [{"$fill": {"output": {"q": {"value": KEY}}}}],
    "lookup": [
        {
            "$lookup": {
                "from": "g",
                "let": {"k": KEY},
                "pipeline": [{"$project": {"z": "$$k"}}],
                "as": "j",
            }
        }
    ],
    "graphLookup": [
        {
            "$graphLookup": {
                "from": "g",
                "startWith": KEY,
                "connectFromField": "a",
                "connectToField": "a",
                "as": "j",
            }
        }
    ],
    "replaceRoot": [{"$replaceRoot": {"newRoot": {"k": KEY}}}],
    "unwind": [{"$unwind": "$v"}, READ],
    "union": [_union(), _sort(_id=1, b=1), READ],
    "union of a sort": [_union(_sort(b=1)), READ],
    "union, group": [_union({"$match": {"a": 1}}), {"$group": {"_id": None, "r": {"$push": KEY}}}],
    "union of a sort, group": [
        _union(_sort(a=1)),
        {"$group": {"_id": "$a", "r": {"$push": KEY}}},
        _sort(_id=1),
    ],
    "union of a window, window": [_union(_window({"a": 1})), _window(reads=KEY)],
    "union of a group": [_union({"$group": {"_id": 1}}), {"$replaceRoot": {"newRoot": {"k": KEY}}}],
    "union, project": [_union({"$match": {"a": 1}}), READ],
}


@pytest.fixture(scope="module")
def filled(rust_mongo: Any, mongod: Any) -> Any:
    for client in (rust_mongo, mongod):
        db = client["sort_key_readers"]
        db["c"].insert_many([{"_id": i, "a": i, "b": i % 2, "v": [1, i]} for i in range(3)])
        db["g"].insert_one({"_id": 0, "a": 9})
    return rust_mongo, mongod


def _run(client: Any, pipeline: list[Any]) -> Any:
    db = client["sort_key_readers"]
    command = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    return mongo_answer(lambda: db.command(command)["cursor"]["firstBatch"])


@pytest.mark.parametrize("reader", READERS)
@pytest.mark.parametrize("head", HEADS)
def test_a_reader(filled: Any, head: str, reader: str) -> None:
    ours, theirs = (_run(client, [*HEADS[head], *READERS[reader]]) for client in filled)
    same(ours, theirs)


LOOSE: list[Any] = [{"$limit": 20}, READ]
SUBS: dict[str, list[dict[str, Any]]] = {
    "sort": [_sort(a=1)],
    "read, sort": [READ, _sort(a=1)],
    "sort, read": [_sort(a=1), {"$addFields": {"z": KEY}}],
    "sort, unwind, read": [_sort(a=1), {"$unwind": "$a"}, {"$addFields": {"z": KEY}}],
    "sort, facet": [_sort(a=1), {"$facet": {"x": [READ]}}],
    "sort, rank": [_sort(a=1), {"$setWindowFields": {"sortBy": {"a": 1}, "output": {}}}],
    "window": [_window({"a": 1})],
    "window, read": [_window({"a": 1}), {"$addFields": {"z": KEY}}],
    "rank": [{"$setWindowFields": {"sortBy": {"a": 1}, "output": {"r": {"$rank": {}}}}}],
    "densify": [DENSIFY],
    "fill": [{"$fill": {"sortBy": {"a": 1}, "output": {"a": {"method": "locf"}}}}],
    "limit, window": [{"$limit": 3}, _window({"a": 1})],
    "limit, fill": [
        {"$limit": 3},
        {"$fill": {"sortBy": {"a": 1}, "output": {"a": {"method": "locf"}}}},
    ],
    "limit, densify": [{"$limit": 3}, DENSIFY],
    "match, window": [{"$match": {"a": {"$gte": 0}}}, _window({"a": 1})],
    "sort, other window": [_sort(b=1), _window({"a": 1})],
    "window by a value": [
        {
            "$setWindowFields": {
                "partitionBy": {"$add": ["$a", 1]},
                "sortBy": {"a": 1},
                "output": {"r": {"$sum": 1}},
            }
        }
    ],
    "window, window by a value": [
        _window({"a": 1}),
        {"$setWindowFields": {"partitionBy": {"$add": ["$a", 1]}, "output": {"r": {"$sum": 1}}}},
    ],
    "nested sort": [{"$limit": 1}, _union(_sort(a=1))],
    "nested sort, read": [{"$limit": 1}, _union(_sort(a=1)), {"$addFields": {"z": KEY}}],
    "nested sort, limit, read": [{"$limit": 1}, _union(_sort(a=1)), *LOOSE],
    "sort, union": [_sort(a=1), _union()],
}


@pytest.mark.parametrize("reader", ["window", "group", "facet", "limited", "union, project"])
@pytest.mark.parametrize("sub", SUBS)
def test_the_keys_a_union_hands_on(filled: Any, sub: str, reader: str) -> None:
    """A sort in the sub-pipeline gives its documents a key where that
    pipeline asks for one."""
    read = {"limited": LOOSE, **READERS}[reader]
    for head in ("none", "limit", "sort"):
        pipeline = [*HEADS[head], _union(*SUBS[sub]), *read]
        ours, theirs = (_run(client, pipeline) for client in filled)
        same(ours, theirs)


RANDOM = {"$meta": "randVal"}
WINDOWS: list[list[Any]] = [
    [{"$setWindowFields": {"sortBy": {"s": RANDOM}, "output": {"r": {"$sum": 1}}}}],
    [{"$setWindowFields": {"sortBy": {"a": 1, "s": RANDOM}, "output": {"r": {"$sum": 1}}}}],
    [
        {
            "$setWindowFields": {
                "partitionBy": "$a",
                "sortBy": {"s": RANDOM},
                "output": {"r": {"$sum": 1}},
            }
        }
    ],
    [{"$fill": {"sortBy": {"s": RANDOM}, "output": {"a": {"method": "locf"}}}}],
    *[
        [{"$setWindowFields": {"partitionBy": by, "output": {"r": {"$sum": 1}}}}]
        for by in ({"p": "$a"}, {"p": "$a", "q": {"r": "$b"}}, {"$add": ["$a", 1]}, {"p": 1})
    ],
    [{"$fill": {"partitionBy": {"p": "$a"}, "output": {"a": {"method": "locf"}}}}],
    [
        {
            "$fill": {
                "sortBy": {"a": 1},
                "partitionByFields": ["b", "q.r"],
                "output": {"z": {"value": 1}, "a": {"method": "linear"}, "y.x": {"value": "$a"}},
            }
        }
    ],
    [{"$fill": {"output": {"z": {"value": {"$add": ["$a", 1]}}}}}],
]


@pytest.mark.parametrize("pipeline", WINDOWS, ids=repr)
def test_the_listed_sort_of_a_window(filled: Any, pipeline: list[Any]) -> None:
    def stages(client: Any) -> Any:
        command = {"aggregate": "c", "pipeline": [{"$limit": 3}, *pipeline], "cursor": {}}
        reply = client["sort_key_readers"].command("explain", command)
        # Not the subject here, and not equal behind a partition computed as an
        # object: a sort key that is one is counted as if it were read from
        # BSON. (`test_explain_memory_counters.py` compares the figures.)
        memory = ("totalDataSizeSortedBytesEstimate", "maxTotalMemoryUsageBytes")
        left = ("executionTimeMillisEstimate", *memory)
        return [{k: v for k, v in s.items() if k not in left} for s in reply["stages"][1:]]

    ours, theirs = (mongo_answer(lambda c=client: stages(c)) for client in filled)
    same(ours, theirs)
