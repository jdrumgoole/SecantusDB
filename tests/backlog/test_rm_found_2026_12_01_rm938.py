"""Found while working RM-938 (2026-12-01)."""

from __future__ import annotations

import contextlib
import datetime
from typing import Any

import pymongo.errors
import pytest

from tests.backlog.opdebug import fresh


def _entry(db: Any, pipeline: list) -> tuple:
    """The plan and engine of the profile entry of `pipeline` over `ts`."""
    db.command("profile", 2)
    with contextlib.suppress(pymongo.errors.OperationFailure):
        list(db.ts.aggregate(pipeline, comment="plan"))
    db.command("profile", 0)
    entry = db["system.profile"].find_one({"command.comment": "plan"}) or {}
    return entry.get("errCode"), entry.get("planSummary"), entry.get("queryFramework")


@pytest.mark.backlog_fixed("RM-985")
@pytest.mark.parametrize(
    "index, match",
    [("v", {"v": {"$gt": 3}}), ("t", {"t": {"$gte": datetime.datetime(2024, 1, 1, 0, 0, 5)}})],
    ids=["measurement", "time"],
)
def test_a_time_series_filter_beside_an_index_names_the_buckets_plan(
    rust_mongo: Any, mongod: Any, index: str, match: dict
) -> None:
    """mongod 8.2.11 says `COLLSCAN` for `{v: {$gt: 3}}` beside `v_1`, and
    `CLUSTERED_IXSCAN` for a bound on the time field beside `t_1` (measured
    2026-12-01). This server named an IXSCAN of the index for both."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[fresh("ts_own")]
        try:
            db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
            base = datetime.datetime(2024, 1, 1)
            db.ts.insert_many(
                [{"t": base + datetime.timedelta(seconds=i), "m": i % 5, "v": i} for i in range(30)]
            )
            db.ts.create_index(index)
            group = {"$group": {"_id": None, "s": {"$sum": "$v"}}}
            answers.append(_entry(db, [{"$match": match}, group]))
        finally:
            client.drop_database(db.name)
    assert answers[0] == answers[1]


@pytest.mark.backlog_fixed("RM-986")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$group": {"_id": None, "a": {"$mergeObjects": "$m"}}}],
        [{"$project": {"a": {"$add": ["$m", "x"]}}}],
        [{"$noSuchStage": {}}],
    ],
    ids=["group", "project", "unparsed"],
)
def test_a_failed_aggregates_entry_names_its_plan(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """mongod 8.2.11's profile entry of an aggregate that fails as it runs
    names its plan and engine; one that fails to parse names neither
    (measured 2026-12-01). This server named neither for either."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[fresh("failed")]
        try:
            db.ts.insert_one({"m": 1})
            answers.append(_entry(db, pipeline))
        finally:
            client.drop_database(db.name)
    assert answers[0] == answers[1]
