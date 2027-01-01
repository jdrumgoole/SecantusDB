"""Skips and limits whose sum is more than an int64 holds, measured against
mongod 8.2.11: two `$skip`s of 2^62 returned every document here, and a sort
with a limit of 2^63 - 1 behind a skip was refused on a time series.

One thing is left out: the `limitAmount` mongod prints for a `find` with a
sort is the sum as it overflowed (a negative number); this server prints the
largest int64.
"""

import datetime
from typing import Any

import pytest

from tests.mongod_live.conftest import same

BIG = 2**62
MAX = 2**63 - 1
SKIP = {"$skip": BIG}
LIMIT = {"$limit": BIG}
SORT = {"$sort": {"x": 1}}
GROUP = {"$group": {"_id": "$x"}}

PIPELINES: dict[str, list[dict]] = {
    "skip, limit": [SKIP, LIMIT],
    "limit, skip": [LIMIT, SKIP],
    "two skips": [SKIP, SKIP],
    "three skips": [SKIP, SKIP, SKIP],
    "sort, skip, limit": [SORT, SKIP, LIMIT],
    "skip, match, limit": [SKIP, {"$match": {"x": 1}}, LIMIT],
    "one skipped": [{"$skip": 1}, {"$limit": MAX}],
    "sort, one skipped": [SORT, {"$skip": 1}, {"$limit": MAX}],
    "the largest": [{"$skip": MAX}, {"$limit": MAX}],
    "behind a group": [GROUP, {"$sort": {"_id": 1}}, SKIP, LIMIT],
    "in a facet": [{"$facet": {"a": [SORT, {"$skip": 1}, {"$limit": MAX}]}}],
    "in a lookup": [SORT, {"$lookup": {"from": "c", "pipeline": [SKIP, LIMIT], "as": "q"}}],
    "in a union": [{"$unionWith": {"coll": "ts", "pipeline": [SKIP, SKIP]}}, SORT],
}
READS: dict[str, dict] = {
    "skip and limit": {"skip": BIG, "limit": BIG},
    "the largest": {"skip": MAX, "limit": MAX},
    "sorted": {"skip": MAX, "limit": MAX, "sort": {"x": 1}},
    "sorted, one skipped": {"skip": 1, "limit": MAX, "sort": {"x": 1}},
}
COLLECTIONS = ("c", "v", "ts", "vts", "none")


def _seeded(client: Any) -> Any:
    client.drop_database("huge")
    db = client["huge"]
    start = datetime.datetime(2024, 1, 1)
    db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
    db.ts.insert_many(
        [
            {"_id": i, "t": start + datetime.timedelta(minutes=i), "m": i % 2, "x": i}
            for i in range(5)
        ]
    )
    db.c.insert_many([{"_id": i, "x": i} for i in range(5)])
    db.command("create", "v", viewOn="c", pipeline=[{"$match": {"x": {"$gte": 0}}}])
    db.command("create", "vts", viewOn="ts", pipeline=[])
    return db


def _ids(docs: list[dict]) -> list:
    """What tells the documents apart: a facet's or a lookup's own too."""
    return [(d.get("_id"), [[x["_id"] for x in d[k]] for k in ("a", "q") if k in d]) for d in docs]


@pytest.mark.parametrize("coll", COLLECTIONS)
def test_a_pipeline(rust_mongo: Any, mongod_rs: Any, coll: str) -> None:
    def run(client: Any) -> dict:
        db = _seeded(client)
        # A union's or an unsorted time series' order is not compared.
        return {name: sorted(_ids(db[coll].aggregate(p)), key=str) for name, p in PIPELINES.items()}

    same(run(rust_mongo), run(mongod_rs))


@pytest.mark.parametrize("coll", COLLECTIONS)
def test_a_find_and_a_count(rust_mongo: Any, mongod_rs: Any, coll: str) -> None:
    def run(client: Any) -> dict:
        db = _seeded(client)
        out = {}
        for name, fields in READS.items():
            out[name] = _ids(db.command({"find": coll, **fields})["cursor"]["firstBatch"])
            count = {k: v for k, v in fields.items() if k != "sort"}
            out[name + ", counted"] = db.command({"count": coll, **count})["n"]
        return out

    same(run(rust_mongo), run(mongod_rs))


def _stages(plan: dict) -> list:
    out = []
    while plan:
        out.append([plan["stage"], plan.get("skipAmount"), plan.get("limitAmount")])
        plan = plan.get("inputStage")
    return out


@pytest.mark.parametrize("coll", ["c", "v"])
@pytest.mark.parametrize(
    "name", ["skip, limit", "two skips", "three skips", "sort, skip, limit", "one skipped"]
)
def test_the_stages_that_do_not_add_up_stay_apart(
    rust_mongo: Any, mongod_rs: Any, coll: str, name: str
) -> None:
    def run(client: Any) -> Any:
        db = _seeded(client)
        reply = db.command(
            {
                "explain": {"aggregate": coll, "pipeline": PIPELINES[name], "cursor": {}},
                "verbosity": "queryPlanner",
            }
        )
        if "stages" not in reply:
            return _stages(reply["queryPlanner"]["winningPlan"])
        first, *rest = reply["stages"]
        return [_stages(first["$cursor"]["queryPlanner"]["winningPlan"]), rest]

    same(run(rust_mongo), run(mongod_rs))
