"""Pipelines over more documents than the server holds at once.

Past 16 MB of input a pipeline is run as mongod runs every one: a stage pulls
a few documents at a time from the one ahead of it, and a blocking stage keeps
to its memory budget and spills the rest. The answer, its order, the errors
and the spills counted are what they were for an input held whole, which is
mongod's. The budgets are lowered here so that the 21 MB of documents pass
them; the same shapes at 360 MB and 2 GB, under a limit on the process's
memory, are measured outside this suite.
"""

from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

import pytest

from tests.mongod_live.conftest import canonical, mongo_answer, same

N = 3_500
DEFAULT = 104_857_600
KNOBS = (
    "internalQueryMaxBlockingSortMemoryUsageBytes",
    "internalDocumentSourceGroupMaxMemoryBytes",
    "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill",
)

SORT = {"$sort": {"k": 1}}
FIRST = {"$group": {"_id": "$k", "d": {"$first": "$$ROOT"}}}
PUSH = {"$group": {"_id": "$h", "d": {"$push": "$p"}, "n": {"$sum": 1}}}
KEYS = {"$project": {"k": 1, "g": 1}}

BY_Z = [{"$sort": {"z": 1}}, {"$project": {"_id": 1}}]

#: Each over `c`, whose documents are 6 KB, unless it names another.
PIPELINES: dict[str, list[dict[str, Any]]] = {
    "sort": [SORT],
    "sort desc": [{"$sort": {"k": -1}}],
    "sort ties": [{"$sort": {"g": 1}}, KEYS],
    "sort limit": [SORT, {"$limit": 2_000}],
    "sort limit one": [SORT, {"$limit": 1}],
    "sort skip limit": [SORT, {"$skip": 900}, {"$limit": 1_500}],
    "sort skip": [SORT, {"$skip": 3_000}],
    "sort on an index": [{"$sort": {"i": 1}}],
    "sort match": [SORT, {"$match": {"g": 3}}],
    "sort project": [SORT, KEYS],
    "sort sort": [SORT, {"$limit": 3_000}, {"$sort": {"g": 1, "_id": -1}}],
    "sort group": [
        SORT,
        {"$group": {"_id": "$g", "f": {"$first": "$_id"}, "l": {"$last": "$k"}}},
        {"$sort": {"_id": 1}},
    ],
    "sort key": [{"$sort": {"g": -1, "k": 1}}, {"$project": {"s": {"$meta": "sortKey"}}}],
    "match sort": [{"$match": {"g": {"$lt": 9}}}, SORT],
    "indexed match sort": [{"$match": {"i": {"$gte": 100}}}, SORT],
    "project sort": [{"$project": {"k": 1, "p": 1}}, SORT],
    "set sort": [{"$set": {"z": {"$multiply": ["$k", -1]}}}, {"$sort": {"z": 1}}],
    "set sort limit": [
        {"$set": {"z": {"$mod": ["$k", 7]}}},
        {"$sort": {"z": 1}},
        {"$limit": 2_500},
    ],
    "unwind sort": [{"$unwind": "$a"}, {"$sort": {"a": 1, "k": 1}}],
    "unwind sort limit": [{"$unwind": "$a"}, {"$sort": {"a": 1, "k": 1}}, {"$limit": 5_000}],
    "limit sort": [{"$limit": 3_200}, SORT],
    "skip sort": [{"$skip": 50}, SORT],
    "count": [SORT, {"$count": "n"}],
    "sort count": [{"$set": {"z": "$k"}}, {"$sort": {"z": 1}}, {"$count": "n"}],
    "group first": [FIRST, {"$sort": {"_id": 1}}],
    "group first count": [FIRST, {"$count": "n"}],
    "group push": [PUSH, {"$sort": {"_id": 1}}],
    "group push unwind": [PUSH, {"$unwind": "$d"}, {"$count": "n"}],
    "group sum": [
        {"$group": {"_id": "$h", "s": {"$sum": "$k"}, "m": {"$max": "$p"}, "a": {"$avg": "$k"}}},
        {"$sort": {"_id": 1}},
    ],
    "group group": [
        {"$group": {"_id": {"g": "$g", "h": "$h"}, "p": {"$push": "$p"}}},
        {"$group": {"_id": "$_id.g", "n": {"$sum": {"$size": "$p"}}}},
        {"$sort": {"_id": 1}},
    ],
    "group on nothing": [{"$group": {"_id": None, "n": {"$sum": "$k"}, "p": {"$last": "$p"}}}],
    "unwind group": [
        {"$unwind": "$a"},
        {"$group": {"_id": {"a": "$a", "h": "$h"}, "p": {"$first": "$p"}}},
        {"$sort": {"_id": 1}},
    ],
    "unwind group sort": [
        {"$unwind": "$a"},
        {"$group": {"_id": "$k", "p": {"$push": "$p"}}},
        {"$sort": {"p": 1, "_id": 1}},
    ],
    "sort by count": [{"$sortByCount": "$g"}, {"$sort": {"_id": 1}}],
    "set match group": [
        {"$set": {"z": {"$add": ["$k", 1]}}},
        {"$match": {"z": {"$gt": 500}}},
        {"$group": {"_id": "$g", "n": {"$sum": "$z"}}},
        {"$sort": {"_id": 1}},
    ],
    "redact sort": [{"$redact": {"$cond": [{"$lt": ["$g", 8]}, "$$KEEP", "$$PRUNE"]}}, SORT],
    "replace root sort": [{"$replaceRoot": {"newRoot": {"p": "$p", "k": "$k"}}}, SORT],
    "lookup sort": [
        {"$lookup": {"from": "small", "localField": "g", "foreignField": "_id", "as": "m"}},
        SORT,
    ],
    "union sort": [{"$unionWith": "small"}, {"$sort": {"k": 1, "_id": 1}}],
    "union group": [
        {"$unionWith": {"coll": "c", "pipeline": [FIRST]}},
        {"$group": {"_id": {"$type": "$d"}, "n": {"$sum": 1}}},
        {"$sort": {"_id": 1}},
    ],
    "window": [
        {
            "$setWindowFields": {
                "partitionBy": "$g",
                "sortBy": {"k": 1},
                "output": {"r": {"$rank": {}}},
            }
        },
        {"$group": {"_id": "$g", "r": {"$sum": "$r"}}},
        {"$sort": {"_id": 1}},
    ],
    "bucket auto": [{"$bucketAuto": {"groupBy": "$k", "buckets": 7}}],
    "bucket": [{"$bucket": {"groupBy": "$k", "boundaries": [0, 100, 4_000]}}],
    "facet": [
        {"$facet": {"a": [{"$count": "n"}], "b": [{"$sort": {"k": -1}}, {"$limit": 3}, KEYS]}}
    ],
    "division by zero after": [
        SORT,
        {"$project": {"x": {"$divide": [1, {"$subtract": ["$k", 3_400]}]}}},
    ],
    "division by zero before": [
        {"$set": {"x": {"$divide": [1, {"$subtract": ["$_id", 3_400]}]}}},
        {"$sort": {"x": 1}},
    ],
    "sum of an error": [
        {"$group": {"_id": "$g", "n": {"$sum": {"$divide": [1, {"$subtract": ["$_id", 3_400]}]}}}}
    ],
}

#: Over `three`, which has three documents.
NESTED: dict[str, list[dict[str, Any]]] = {
    "lookup sort": [{"$lookup": {"from": "c", "pipeline": [SORT, KEYS], "as": "m"}}],
    "lookup sort limit": [
        {"$lookup": {"from": "c", "pipeline": [{"$sort": {"p": 1}}, {"$limit": 5}], "as": "m"}}
    ],
    "lookup let": [
        {
            "$lookup": {
                "from": "c",
                "let": {"g": "$_id"},
                "pipeline": [{"$match": {"$expr": {"$eq": ["$g", "$$g"]}}}, SORT, {"$limit": 9}],
                "as": "m",
            }
        }
    ],
    "lookup group": [
        {"$lookup": {"from": "c", "pipeline": [FIRST, {"$count": "n"}], "as": "m"}},
    ],
    "lookup equality": [
        {"$lookup": {"from": "c", "localField": "_id", "foreignField": "g", "as": "m"}},
        {"$project": {"n": {"$size": "$m"}, "f": {"$first": "$m._id"}}},
    ],
    "lookup equality pipeline": [
        {
            "$lookup": {
                "from": "c",
                "localField": "_id",
                "foreignField": "g",
                "pipeline": [{"$sort": {"k": -1}}, KEYS],
                "as": "m",
            }
        }
    ],
    "union": [{"$unionWith": "c"}],
    "union sort": [{"$unionWith": {"coll": "c", "pipeline": [SORT]}}],
    "union group": [{"$unionWith": {"coll": "c", "pipeline": [FIRST]}}, {"$count": "n"}],
    "union sort project": [{"$unionWith": {"coll": "c", "pipeline": [SORT, KEYS]}}],
    "union match sort project": [
        {"$unionWith": {"coll": "c", "pipeline": [{"$match": {"g": 3}}, SORT, KEYS]}}
    ],
    "union sort on an index": [
        {"$unionWith": {"coll": "c", "pipeline": [{"$sort": {"i": 1}}, KEYS]}}
    ],
    "lookup set sort project": [
        {"$lookup": {"from": "c", "pipeline": [{"$set": {"z": "$k"}}, *BY_Z], "as": "m"}}
    ],
    "union view": [{"$unionWith": {"coll": "v", "pipeline": [KEYS]}}],
    "union then sort": [{"$unionWith": "c"}, {"$sort": {"k": 1, "_id": 1}}],
}


@contextmanager
def budget(client: Any, size: int) -> Iterator[None]:
    for name in KNOBS:
        client.admin.command({"setParameter": 1, name: size})
    try:
        yield
    finally:
        for name in KNOBS:
            client.admin.command({"setParameter": 1, name: DEFAULT})


@pytest.fixture(scope="module")
def loaded(rust_mongo: Any, mongod: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod):
        client.drop_database("large_pipelines")
        db = client.large_pipelines
        for at in range(0, N, 500):
            db.c.insert_many(
                [
                    {
                        "_id": i,
                        "k": i * 2_711 % N,
                        "g": i % 11,
                        "h": i % 301,
                        "i": (i * 37) % N,
                        "a": [i % 5, i % 7],
                        "p": f"{i * 7_919 % 100_003:06}" * 1_000,
                    }
                    for i in range(at, at + 500)
                ]
            )
        db.c.create_index("i")
        db.small.insert_many([{"_id": i, "k": i * 300, "n": f"n{i}"} for i in range(11)])
        db.three.insert_many([{"_id": i} for i in range(3)])
        db.command({"create": "v", "viewOn": "c", "pipeline": [{"$sort": {"k": -1}}]})
    return rust_mongo.large_pipelines, mongod.large_pipelines


def _spills(db: Any) -> dict[str, Any]:
    query = db.client.admin.command("serverStatus")["metrics"]["query"]
    found = {"sort": query["sort"], "group": query["group"]}
    return {
        f"{stage}.{name}": n
        for stage, counts in found.items()
        for name, n in counts.items()
        if name in ("spillToDisk", "spills", "spilledRecords", "spillFileSizeBytes")
        # A file's size is a compressor's.
        and name != "spillFileSizeBytes"
    }


def _run(db: Any, coll: str, pipeline: list, size: int, disk: bool, batch: int) -> tuple:
    with budget(db.client, size):
        before = _spills(db)
        answer = mongo_answer(
            lambda: list(db[coll].aggregate(pipeline, allowDiskUse=disk, batchSize=batch))
        )
        after = _spills(db)
    return answer, {name: after[name] - before[name] for name in after}


def _alike(ours: tuple, theirs: tuple) -> None:
    """[`same`], of megabytes of documents: the first that differs is shown."""
    (mine, my_spills), (reference, its_spills) = ours, theirs
    if mine[0] == reference[0] == "ok":
        assert len(mine[1]) == len(reference[1])
        for at, (a, b) in enumerate(zip(mine[1], reference[1], strict=True)):
            if a != b or canonical(a) != canonical(b):
                pytest.fail(f"document {at}: {canonical(a)[:400]}\n  mongod: {canonical(b)[:400]}")
    else:
        assert str(mine)[:600] == str(reference)[:600]
    same(my_spills, its_spills)


CASES = [
    *((name, "c", pipeline) for name, pipeline in PIPELINES.items()),
    *((f"view {name}", "v", PIPELINES[name]) for name in ("sort", "group first", "sort skip")),
    ("view", "v", []),
    *((f"nested {name}", "three", pipeline) for name, pipeline in NESTED.items()),
]


@pytest.mark.parametrize("size", [DEFAULT, 5_000_000])
@pytest.mark.parametrize(("coll", "pipeline"), [c[1:] for c in CASES], ids=[c[0] for c in CASES])
def test_a_large_input_answers_as_mongods(
    loaded: tuple[Any, Any], coll: str, pipeline: list, size: int
) -> None:
    for disk in (True, False):
        ours, theirs = (_run(db, coll, pipeline, size, disk, 700) for db in loaded)
        _alike(ours, theirs)


#: Limited sorts with ties over `ties`: which of them a limit keeps, and in
#: what order, is the sorter's own, and depends on whether it spilled.
LIMITED: dict[str, list[dict[str, Any]]] = {
    "plan": [{"$sort": {"z": 1}}, {"$limit": 0}],
    "plan project": [{"$sort": {"z": 1}}, {"$limit": 0}, {"$project": {"z": 1}}],
    "group": [
        {"$sort": {"z": 1}},
        {"$limit": 0},
        {"$group": {"_id": None, "p": {"$push": "$_id"}}},
    ],
    "set": [{"$set": {"y": "$z"}}, {"$sort": {"y": 1}}, {"$limit": 0}],
}


@pytest.fixture(scope="module")
def ties(loaded: tuple[Any, Any]) -> tuple[Any, Any]:
    for db in loaded:
        db.ties.insert_many([{"_id": i, "z": i * 7 % 5, "p": "x" * 300} for i in range(1_500)])
    return loaded


@pytest.mark.parametrize("size", [DEFAULT, 200_000, 50_000])
@pytest.mark.parametrize("pipeline", LIMITED.values(), ids=LIMITED)
def test_a_limited_sort_that_spills_keeps_mongods_ties(
    ties: tuple[Any, Any], pipeline: list, size: int
) -> None:
    for limit in (1, 2, 150, 900, 1_000, 2_000):
        run = [{"$limit": limit} if "$limit" in stage else stage for stage in pipeline]
        ours, theirs = (_run(db, "ties", run, size, True, 0) for db in ties)
        _alike(ours, theirs)


BUCKET = {"$bucket": {"groupBy": "$z", "boundaries": [0, 3]}}

#: A `$bucket` with no default, given a value outside its boundaries: 7158303
#: from the slot-based engine, 40066 from the classic one.
OUTSIDE: dict[str, list[dict[str, Any]]] = {
    "slots": [BUCKET],
    "slots behind a match": [{"$match": {"_id": {"$gt": 0}}}, BUCKET],
    "classic behind an unwind": [{"$unwind": "$z"}, BUCKET],
    "classic as written": [{"$_internalInhibitOptimization": {}}, BUCKET],
    "facet": [{"$facet": {"a": [BUCKET]}}],
    "lookup": [{"$lookup": {"from": "ties", "pipeline": [BUCKET], "as": "x"}}],
    "union": [{"$unionWith": {"coll": "ties", "pipeline": [BUCKET]}}],
}


@pytest.mark.parametrize("pipeline", OUTSIDE.values(), ids=OUTSIDE)
def test_a_value_in_no_bucket_is_refused_by_the_engine_that_ran(
    ties: tuple[Any, Any], pipeline: list
) -> None:
    ours, theirs = (mongo_answer(lambda db=db: list(db.ties.aggregate(pipeline))) for db in ties)
    assert theirs[0] != "ok"
    assert str(ours) == str(theirs)


JOINED = {
    "from": "c",
    "let": {"n": "$n"},
    "pipeline": [{"$match": {"$expr": {"$lt": ["$g", "$$n"]}}}, SORT],
    "as": "m",
}
JOIN = [{"$lookup": JOINED}, {"$project": {"_id": 1}}]
ONCE = [{"$lookup": {"from": "c", "pipeline": [SORT], "as": "m"}}, {"$project": {"_id": 1}}]

#: Runs of a `$lookup` with too little memory for its pipeline's sort. Its
#: plan is on trial until its second run made the plan cache's entry active.
REFUSED: dict[str, list[tuple[str, list[dict[str, Any]], bool]]] = {
    "never cached": [("three", ONCE, False)] * 4,
    "cached": [("three", ONCE, True)] * 2 + [("three", ONCE, False)] * 2,
    "half cached": [("three", ONCE, True)] + [("three", ONCE, False)] * 3,
    "in one command": [("outer", [{"$sort": {"_id": 1}}, *JOIN], False)] * 3,
    "a set below": [
        (
            "three",
            [{"$lookup": {"from": "c", "pipeline": [{"$set": {"z": "$k"}}, *BY_Z], "as": "m"}}],
            False,
        )
    ],
    "in a union": [("three", [{"$unionWith": {"coll": "three", "pipeline": ONCE}}], False)] * 3,
    "in a facet": [("three", [{"$facet": {"a": ONCE}}], False)] * 3,
    "a union in it": [
        (
            "three",
            [
                {
                    "$lookup": {
                        "from": "three",
                        "pipeline": [{"$unionWith": {"coll": "c", "pipeline": [SORT]}}],
                        "as": "m",
                    }
                }
            ],
            False,
        )
    ],
}


@pytest.mark.parametrize("batch", [0, 1])
@pytest.mark.parametrize("runs", REFUSED.values(), ids=REFUSED)
def test_a_refused_sort_of_a_lookup_says_whether_its_plan_was_on_trial(
    loaded: tuple[Any, Any], runs: list[tuple[str, list, bool]], batch: int
) -> None:
    """A sort's budget is read by the pipelines of a `$unionWith` as well."""
    for db in loaded:
        db.outer.drop()
        db.outer.insert_many([{"_id": i, "n": n} for i, n in enumerate([1, 1, 1, 9, 1])])
        db.command({"planCacheClear": "c"})
    for coll, pipeline, disk in runs:
        more = {"batchSize": batch} if batch else {}
        answers = []
        for db in loaded:
            with budget(db.client, 5_000_000):
                answers.append(
                    mongo_answer(
                        lambda db=db: list(
                            db[coll].aggregate(pipeline, allowDiskUse=disk, **more)
                        )
                    )
                )
        ours, theirs = answers
        assert (ours[0], str(ours)[:600]) == (theirs[0], str(theirs)[:600])
