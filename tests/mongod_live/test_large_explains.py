"""`explain` with `executionStats` of stages that sort, group and join more
than they may hold, against mongod 8.2.11.

As `test_large_pipelines.py`, whose documents these are. Each stage's counts
are compared, the bytes it held and what it spilled included. A run of an
explained pipeline is let go of as it is read, a stage at a time, so an
explain of a large collection is not what ends the process.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import mongo_answer, same
from tests.mongod_live.test_large_pipelines import loaded  # noqa: F401
from tests.mongod_live.test_large_stages import BUCKET_BUDGET, SORT_BUDGET, WINDOW_BUDGET, knobs

SPILLS = 5_000_000
GROUP_BUDGETS = (
    "internalDocumentSourceGroupMaxMemoryBytes",
    "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill",
)
CLASSIC: dict[str, Any] = {"$_internalInhibitOptimization": {}}
SORT: dict[str, Any] = {"$sort": {"k": 1}}
COUNT = {"$count": "n"}
GROUPED = {"$group": {"_id": "$k", "d": {"$first": "$$ROOT"}}}
WINDOW = {
    "$setWindowFields": {
        "partitionBy": "$g",
        "sortBy": {"k": 1},
        "output": {"r": {"$sum": "$k", "window": {"documents": ["unbounded", 0]}}},
    }
}

PIPELINES: dict[str, tuple[str, list]] = {
    "scan": ("c", [{"$match": {}}]),
    "sort": ("c", [SORT]),
    "sort in the pipeline": ("c", [CLASSIC, SORT]),
    "sort and one group": ("c", [SORT, {"$group": {"_id": None, "f": {"$first": "$_id"}}}]),
    "sort and groups": ("c", [SORT, {"$group": {"_id": "$g", "f": {"$last": "$_id"}}}]),
    "group": ("c", [GROUPED]),
    "group in the pipeline": ("c", [CLASSIC, GROUPED]),
    "push": ("c", [CLASSIC, {"$group": {"_id": "$h", "d": {"$push": "$p"}}}]),
    "window": ("c", [WINDOW]),
    "window of few fields": ("c", [WINDOW, {"$project": {"r": 1}}]),
    "buckets": (
        "c",
        [{"$bucketAuto": {"groupBy": "$k", "buckets": 9, "output": {"d": {"$first": "$p"}}}}],
    ),
    "facet": ("c", [{"$facet": {"a": [SORT, COUNT], "b": [COUNT]}}]),
    "facet of sorts": (
        "c",
        [{"$facet": {"a": [SORT, {"$limit": 2}], "b": [{"$sort": {"i": 1}}, {"$limit": 1}]}}],
    ),
    "union": ("three", [{"$unionWith": "c"}, COUNT]),
    "graph": (
        "small",
        [
            {
                "$graphLookup": {
                    "from": "three",
                    "startWith": "$_id",
                    "connectFromField": "_id",
                    "connectToField": "_id",
                    "as": "m",
                }
            }
        ],
    ),
}

# Not a stage's counts, or a matter of time and of the compressor.
LEFT_OUT = {
    "executionTimeMillis",
    "executionTimeMillisEstimate",
    "isCached",
    "optimizationTimeMillis",
    "planCacheKey",
    "planCacheShapeHash",
    "queryHash",
    "queryShapeHash",
    "restoreState",
    "saveState",
    "slotBasedPlan",
    "spilledDataStorageSize",
}


def _counts(value: Any) -> Any:
    if isinstance(value, dict):
        return {k: _counts(v) for k, v in value.items() if k not in LEFT_OUT}
    return [_counts(v) for v in value] if isinstance(value, list) else value


def _explained(db: Any, command: dict) -> tuple:
    def run() -> dict:
        reply = db.command("explain", command, verbosity="executionStats")
        return _counts(
            {k: reply[k] for k in ("stages", "queryPlanner", "executionStats") if k in reply}
        )

    return mongo_answer(run)


def _aggregate(coll: str, pipeline: list, **options: Any) -> dict:
    return {"aggregate": coll, "pipeline": pipeline, "cursor": {}, **options}


@pytest.mark.parametrize("budget", [SPILLS, 104_857_600])
@pytest.mark.parametrize("name", PIPELINES)
def test_an_explained_stage_counts_what_mongods_does(
    loaded: tuple[Any, Any],  # noqa: F811
    name: str,
    budget: int,
) -> None:
    coll, pipeline = PIPELINES[name]
    knob = [SORT_BUDGET, WINDOW_BUDGET, BUCKET_BUDGET, *GROUP_BUDGETS]
    found = []
    for db in loaded:
        with knobs(db.client, **dict.fromkeys(knob, budget)):
            found.append(_explained(db, _aggregate(coll, pipeline, allowDiskUse=True)))
    assert found[1][0] == "ok"
    same(*found)


@pytest.mark.parametrize(
    "command",
    [
        {"find": "c", "sort": {"k": 1}},
        {"find": "c", "filter": {"g": {"$gt": 2}}, "sort": {"k": -1}},
        {"find": "c", "sort": {"k": 1}, "projection": {"p": 1}},
        {"find": "c", "sort": {"k": 1}, "limit": 2_000},
        _aggregate("c", [SORT]),
        _aggregate("c", [SORT, CLASSIC]),
        _aggregate("c", [CLASSIC, SORT]),
    ],
    ids=["find", "filtered", "projected", "limited", "aggregate", "cursor", "pipeline"],
)
def test_an_explained_sort_that_may_not_spill_fails_as_mongods(
    loaded: tuple[Any, Any],  # noqa: F811
    command: dict,
) -> None:
    """It stops at the document it could not hold, with that said."""
    found = []
    for db in loaded:
        with knobs(db.client, **{SORT_BUDGET: SPILLS}):
            found.append(_explained(db, {**command, "allowDiskUse": False}))
    same(*found)


JOIN = {"$lookup": {"from": "few", "localField": "z", "foreignField": "z", "as": "m"}}
UNWIND = {"$unwind": "$m"}
BY = {"$group": {"_id": "$m.k"}}

BEHIND: dict[str, list] = {
    "nothing": [],
    "a match": [{"$match": {"$expr": {"$gte": ["$m.k", 5]}}}],
    "a group": [BY],
    "two groups": [BY, {"$group": {"_id": None}}],
    "a sort and a group": [{"$sort": {"m.k": 1}}, BY],
    "a limit not met and a group": [{"$limit": 100}, BY],
    "a limit met and a group": [{"$limit": 16}, BY],
    "buckets": [{"$bucketAuto": {"groupBy": "$m.k", "buckets": 2}}],
    "a facet": [{"$facet": {"a": [{"$limit": 1}]}}],
    "a facet that counts twice": [{"$facet": {"a": [COUNT], "b": [COUNT]}}],
    "a limit of one search": [{"$limit": 15}],
    "a limit of two": [{"$limit": 16}],
    "a skip and a limit": [{"$skip": 14}, {"$limit": 2}],
    "a limit of all": [{"$limit": 50}],
}


@pytest.mark.parametrize("name", BEHIND)
def test_a_join_counts_the_searches_what_is_behind_it_asked_for(
    loaded: tuple[Any, Any],  # noqa: F811
    name: str,
) -> None:
    """A stage that groups has the last search counted once more."""
    found = []
    for db in loaded:
        db.few.drop()
        db.few.insert_many(
            [{"_id": i, "k": i, **({"z": i % 3} if i % 2 else {})} for i in range(30)]
        )
        db.five.drop()
        db.five.insert_many([{"_id": i, **({"z": i} if i % 2 else {})} for i in range(5)])
        pipeline = [CLASSIC, JOIN, UNWIND, *BEHIND[name]]
        kind, reply = _explained(db, _aggregate("five", pipeline))[:2]
        joins = [stage for stage in reply["stages"] if "$lookup" in stage]
        found.append((kind, joins))
    same(*found)
