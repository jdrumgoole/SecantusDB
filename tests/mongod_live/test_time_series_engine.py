"""The plan and engine a time-series `aggregate`'s profile entry names
(RM-938), against a live mongod.

mongod chooses the engine after it has rewritten the pipeline over the
buckets, so each scenario here is one of those rewrites, or just misses one.
"""

from __future__ import annotations

import datetime
import uuid
from typing import Any

import pytest

BASE = datetime.datetime(2024, 1, 1)


def _group(key: Any = "$m", **accumulators: Any) -> dict:
    return {"$group": {"_id": key, **accumulators}}


SUM = _group(None, s={"$sum": "$v"})
COUNT = _group(n={"$sum": 1})
FIRST = _group(a={"$first": "$v"})
LAST = _group(a={"$last": "$v"})
PUSH = _group(a={"$push": "$v"})
META = {"$match": {"m": 1}}
VALUE = {"$match": {"v": {"$gt": 3}}}
TIME = {"$match": {"t": {"$gte": BASE + datetime.timedelta(seconds=5)}}}
LIMIT = {"$limit": 7}
SKIP = {"$skip": 3}
SET = {"$set": {"w": 1}}
PROJECT = {"$project": {"v": 1, "m": 1}}
COMPUTED = {"$project": {"q": {"$add": ["$v", 1]}}}


def _sort(**by: int) -> dict:
    return {"$sort": by}


PIPELINES: list[list[dict]] = [
    # No filter of the unpacking's own: only a $group right behind it.
    [SUM],
    [LIMIT, SUM],
    [SKIP, LIMIT, SUM],
    [META, LIMIT, SUM],
    [PROJECT, SUM],
    [PROJECT, LIMIT, SUM],
    [COMPUTED, SUM],
    [SET, SUM],
    # With one, what follows may stay behind it.
    [VALUE, LIMIT, SUM],
    [TIME, SKIP, SUM],
    [VALUE, LIMIT],
    [VALUE, PROJECT],
    [VALUE, LIMIT, SET, SUM],
    [VALUE, SET, SUM],
    [VALUE, {"$unwind": "$v"}, SUM],
    [VALUE, {"$unwind": "$v"}],
    [VALUE, _group(a={"$first": "$$ROOT"})],
    # A $sort: the buckets', the unpacking's, or the group's.
    [_sort(m=1), SUM],
    [_sort(m=1), LIMIT, SUM],
    [VALUE, _sort(m=1), SUM],
    [_sort(m=1, t=1), SUM],
    [_sort(v=1), SUM],
    [VALUE, _sort(v=1), SUM],
    [VALUE, _sort(t=1), SUM],
    [VALUE, _sort(v=1, t=1), SUM],
    [_sort(v=1), FIRST],
    [_sort(v=1), PUSH],
    [_sort(v=1), _group(a={"$first": "$v"}, b={"$sum": 1})],
    [_sort(v=1), _group(a={"$first": "$v"}, b={"$push": "$v"})],
    [_sort(v=1), PROJECT, FIRST],
    # The last point of each series.
    [_sort(t=1), LAST],
    [_sort(t=1), FIRST],
    [_sort(m=1, t=-1), FIRST],
    [_sort(m=1, t=-1), LAST],
    [_sort(t=1), _group(None, a={"$last": "$v"})],
    [VALUE, _sort(t=1), LAST],
    # A count of the buckets' measurements, and a distinct scan.
    [COUNT],
    [PROJECT, COUNT],
    [VALUE, COUNT],
    [{"$count": "n"}],
    [{"$sortByCount": "$m"}],
    [{"$sortByCount": "$v"}],
    [_group({"x": "$m"}, n={"$sum": 1})],
    [_group(n={"$sum": 1}, b={"$min": "$v"})],
    [_group(n={"$sum": 1}, b={"$min": "$t"})],
    [_group(n={"$sum": 1}, b={"$sum": "$v"})],
    [_group("$v", n={"$sum": 1})],
    [_group()],
    [_group({"x": "$m"})],
    [_group("$v")],
]


def _plans(client: Any) -> list[tuple]:
    db = client["rm938_" + uuid.uuid4().hex[:8]]
    try:
        db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
        db.ts.insert_many(
            [{"t": BASE + datetime.timedelta(seconds=i), "m": i % 5, "v": i} for i in range(30)]
        )
        db.command("profile", 2)
        for i, pipeline in enumerate(PIPELINES):
            list(db.ts.aggregate(pipeline, comment=f"plan{i}"))
        db.command("profile", 0)
        out = []
        for i, pipeline in enumerate(PIPELINES):
            entry = db["system.profile"].find_one({"command.comment": f"plan{i}"})
            assert entry is not None, pipeline
            out.append((str(pipeline), entry.get("planSummary"), entry.get("queryFramework")))
        return out
    finally:
        client.drop_database(db.name)


@pytest.mark.mongod_live
def test_a_time_series_aggregate_names_mongods_plan_and_engine(
    rust_mongo: Any, mongod: Any
) -> None:
    want = _plans(mongod)
    assert {framework for _, _, framework in want} == {"classic", "sbe"}
    assert _plans(rust_mongo) == want
