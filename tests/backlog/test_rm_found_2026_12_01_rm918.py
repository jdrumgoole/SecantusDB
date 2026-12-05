"""Found while working RM-918, `$natural` hints on time-series collections (2026-12-01)."""

from __future__ import annotations

import datetime
import time
from collections.abc import Callable
from typing import Any

import pytest
from bson import Decimal128, Int64

from tests.backlog.conftest import mongo_answer
from tests.backlog.opdebug import fresh

BASE = datetime.datetime(2024, 1, 1)
WINDOW = datetime.timedelta(hours=2)
BACKWARD = {"$natural": -1}


def _both(rust_mongo: Any, mongod: Any, ask: Callable[[Any], Any]) -> tuple[Any, Any]:
    """`ask` over each server's own five buckets of six, one series to a window."""
    answers = []
    for client in (rust_mongo, mongod):
        db = client[fresh("rm918")]
        try:
            db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
            db.ts.insert_many(
                [
                    {"t": BASE + WINDOW * (i % 5) + datetime.timedelta(seconds=i), "m": i % 5}
                    | {"v": i}
                    for i in range(30)
                ]
            )
            db.plain.insert_many([{"_id": i} for i in range(3)])
            answers.append(ask(db))
        finally:
            client.drop_database(db.name)
    return answers[0], answers[1]


def _values(db: Any, command: dict) -> Any:
    return mongo_answer(
        lambda: [d.get("v", d) for d in db.command(command)["cursor"]["firstBatch"]]
    )


@pytest.mark.backlog_fixed("RM-918")
@pytest.mark.parametrize(
    "command",
    [
        {"find": "ts", "sort": BACKWARD},
        {"find": "ts", "filter": {"m": 1}, "hint": BACKWARD},
        {"find": "ts", "filter": {"t": {"$lt": BASE + 2 * WINDOW}}, "hint": BACKWARD},
        {"find": "ts", "hint": BACKWARD, "skip": 8, "limit": 3, "projection": {"v": 1}},
        {"find": "ts", "hint": BACKWARD, "collation": {"locale": "en"}},
        {"find": "ts", "hint": {"$natural": Decimal128("-1")}},
        {"aggregate": "ts", "pipeline": [], "cursor": {}, "hint": BACKWARD},
        {
            "aggregate": "ts",
            "pipeline": [{"$match": {"v": {"$gt": 5}}}, {"$project": {"v": 1, "_id": 0}}],
            "cursor": {},
            "hint": BACKWARD,
        },
        {
            "aggregate": "ts",
            "pipeline": [{"$group": {"_id": None, "all": {"$push": "$v"}}}],
            "cursor": {},
            "hint": BACKWARD,
        },
    ],
    ids=["sort", "meta", "time", "skip", "collation", "decimal", "agg", "project", "group"],
)
def test_a_backward_time_series_read(rust_mongo: Any, mongod: Any, command: dict) -> None:
    """mongod 8.2.11 reads the buckets last to first, each first measurement
    first, on every path of a read. This server read them forward."""
    rust, real = _both(rust_mongo, mongod, lambda db: _values(db, command))
    assert rust == real


@pytest.mark.backlog_fixed("RM-918")
def test_a_backward_time_series_read_goes_on_past_its_first_buffer(
    rust_mongo: Any, mongod: Any
) -> None:
    """300 buckets read to the end: each buffer goes on below the last `_id`
    it read. Then the collection is emptied under a cursor: mongod 8.2.11
    still returns the 32 buckets it buffered (160 measurements)."""

    def ask(db: Any) -> Any:
        db.create_collection("big", timeseries={"timeField": "t", "metaField": "m"})
        db.big.insert_many(
            [
                {"t": BASE + WINDOW * (i // 5) + datetime.timedelta(seconds=i % 5), "m": 1, "v": i}
                for i in range(1500)
            ]
        )
        out = []
        for empty in (False, True):
            cursor = db.command({"find": "big", "hint": BACKWARD, "batchSize": 5})["cursor"]
            got = [d["v"] for d in cursor["firstBatch"]]
            if empty:
                db.big.delete_many({})
            while cursor["id"]:
                more = {"getMore": cursor["id"], "collection": "big", "batchSize": 400}
                cursor = db.command(more)["cursor"]
                got += [d["v"] for d in cursor["nextBatch"]]
            out.append(got)
        return out

    rust, real = _both(rust_mongo, mongod, ask)
    assert rust == real


@pytest.mark.backlog_fixed("RM-918")
def test_a_backward_time_series_read_counts_its_buckets(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's profile entry counts five buckets and no key. This
    server read them whole and counted nothing."""

    def ask(db: Any) -> Any:
        db.command("profile", 2)
        try:
            db.command({"find": "ts", "hint": BACKWARD, "comment": "rm918"})
        finally:
            db.command("profile", 0)
        return _profiled(db, "rm918")

    rust, real = _both(rust_mongo, mongod, ask)
    assert rust == real


def _profiled(db: Any, comment: str) -> Any:
    """What the profile entry of the command marked `comment` counted."""
    for _ in range(100):
        entry = db["system.profile"].find_one({"command.comment": comment})
        if entry:
            return [entry.get(k) for k in ("planSummary", "docsExamined", "keysExamined")]
        time.sleep(0.02)
    return None


@pytest.mark.backlog_fixed("RM-1046")
@pytest.mark.parametrize("direction", [2, 1.5, Decimal128("1.5"), Int64(-1), float("nan"), True])
@pytest.mark.parametrize("coll", ["ts", "plain", "missing"])
def test_every_command_checks_a_natural_hints_direction(
    rust_mongo: Any, mongod: Any, coll: str, direction: Any
) -> None:
    """mongod 8.2.11 takes a number equal to 1 or -1 and nothing else. This
    server took 1.5 as 1, and an `aggregate` (explained or not) and an
    `update` took any direction. A `distinct` of a collection that is not
    there was refused, where mongod plans nothing and answers."""
    hint = {"$natural": direction}
    aggregate = {"aggregate": coll, "pipeline": [], "cursor": {}, "hint": hint}
    update = {"q": {"m": 99}, "u": {"$set": {"m": 98}}, "multi": True, "hint": hint}

    def ask(db: Any) -> Any:
        def ran(command: dict) -> Any:
            def run() -> Any:
                reply = db.command(command)
                return [reply.get("n"), reply.get("writeErrors")]

            return mongo_answer(run)

        return [
            ran({"find": coll, "hint": hint}),
            ran(aggregate),
            ran({"explain": aggregate, "verbosity": "queryPlanner"}),
            ran({"count": coll, "hint": hint}),
            ran({"distinct": coll, "key": "v", "hint": hint}),
            ran({"update": coll, "updates": [update]}),
            ran({"delete": coll, "deletes": [{"q": {"m": 99}, "limit": 0, "hint": hint}]}),
        ]

    rust, real = _both(rust_mongo, mongod, ask)
    assert rust == real


@pytest.mark.backlog_fixed("RM-1047")
def test_a_hinted_geo_near_of_a_missing_collection(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 says the collection does not exist (26). This server
    looked for its indexes first (27)."""
    command = {
        "aggregate": "missing",
        "pipeline": [{"$geoNear": {"near": [0, 0], "distanceField": "d"}}],
        "cursor": {},
        "hint": {"$natural": 1},
    }

    def ask(db: Any) -> Any:
        return str(_values(db, command)).replace(db.name, "db")

    rust, real = _both(rust_mongo, mongod, ask)
    assert rust == real


@pytest.mark.backlog_fixed("RM-1043")
@pytest.mark.parametrize(
    "command",
    [
        {"find": "ts", "sort": {"m": 1}},
        {"find": "ts", "sort": {"m": 1}, "hint": BACKWARD},
        {"find": "ts", "sort": {"m": -1}, "filter": {"v": {"$gt": 3}}},
        {"aggregate": "ts", "pipeline": [{"$sort": {"m": 1}}], "cursor": {}},
        {
            "aggregate": "ts",
            "pipeline": [{"$match": {"m": {"$gte": 2}}}, {"$sort": {"m": -1}}, {"$limit": 9}],
            "cursor": {},
        },
    ],
    ids=["none", "backward", "descending", "agg", "agg-match"],
)
def test_a_meta_sort_of_a_time_series_collection_sorts_its_buckets(
    rust_mongo: Any, mongod: Any, command: dict
) -> None:
    """mongod 8.2.11 sorts the buckets, below the unpacking, so each series'
    measurements stay in their bucket's order (0, 5, 10, ...). This server
    sorted the measurements, and left equal ones in its sorter's order."""
    rust, real = _both(rust_mongo, mongod, lambda db: _values(db, command))
    assert rust == real


@pytest.mark.backlog_fixed("RM-1044")
@pytest.mark.parametrize(
    "bound", [{"$lt": BASE + 2 * WINDOW}, {"$gt": BASE + 2 * WINDOW}], ids=["lt", "gt"]
)
@pytest.mark.parametrize("hint", [None, BACKWARD], ids=["forward", "backward"])
def test_a_time_bound_on_a_time_series_collection_bounds_what_is_examined(
    rust_mongo: Any, mongod: Any, bound: dict, hint: dict | None
) -> None:
    """mongod 8.2.11 starts and stops its clustered scan at the bucket `_id`s
    the bound gives: 3 of 5 buckets examined (2 and 4 read backward). This
    server counted all 5."""

    def ask(db: Any) -> Any:
        command = {"find": "ts", "filter": {"t": bound}, "comment": "rm918"}
        if hint:
            command["hint"] = hint
        db.command("profile", 2)
        try:
            db.command(command)
        finally:
            db.command("profile", 0)
        return _profiled(db, "rm918")

    rust, real = _both(rust_mongo, mongod, ask)
    assert rust == real


@pytest.mark.backlog_fixed("RM-1045")
def test_a_geo_near_of_a_time_series_collection_needs_its_key(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 refuses a `$geoNear` with no `key` with 5892921. This
    server said it found no geo index (27)."""
    command = {
        "aggregate": "ts",
        "pipeline": [{"$geoNear": {"near": [0, 0], "distanceField": "d"}}],
        "cursor": {},
    }
    rust, real = _both(rust_mongo, mongod, lambda db: _values(db, command))
    assert rust == real


@pytest.mark.backlog_fixed("RM-1043")
@pytest.mark.parametrize(
    "command",
    [
        {"find": "ties", "sort": {"m": 1}},
        {"find": "ties", "sort": {"m": -1}, "hint": BACKWARD},
        {"aggregate": "ties", "pipeline": [{"$sort": {"m": 1}}], "cursor": {}},
    ],
    ids=["none", "backward", "agg"],
)
def test_a_meta_sort_orders_the_buckets_of_one_series(
    rust_mongo: Any, mongod: Any, command: dict
) -> None:
    """Three series of four buckets each, written out of time order: mongod
    8.2.11 orders the buckets of one series as its sort of the buckets does.
    This server sorted the measurements."""

    def ask(db: Any) -> Any:
        db.create_collection("ties", timeseries={"timeField": "t", "metaField": "m"})
        for w in (2, 0, 3, 1):
            db.ties.insert_many(
                [
                    {
                        "t": BASE + WINDOW * w * 2 + datetime.timedelta(seconds=i),
                        "m": i % 3,
                        "v": w * 10 + i,
                    }
                    for i in range(6)
                ]
            )
        return _values(db, command)

    rust, real = _both(rust_mongo, mongod, ask)
    assert rust == real


@pytest.mark.backlog_fixed("RM-1044")
@pytest.mark.parametrize("bound", ["$lt", "$gt"])
@pytest.mark.parametrize(
    "stage",
    [{"$project": {"v": 1}}, {"$group": {"_id": "$m", "n": {"$sum": 1}}}],
    ids=["project", "group"],
)
@pytest.mark.parametrize("hint", [None, BACKWARD], ids=["forward", "backward"])
def test_a_time_bound_bounds_what_the_slot_based_engine_examines(
    rust_mongo: Any, mongod: Any, bound: str, stage: dict, hint: dict | None
) -> None:
    """mongod 8.2.11's slot-based engine stops its clustered scan at the
    bound without counting the bucket past it (2 of 5 for `t < base + 4h`).
    This server counted all 5."""

    def ask(db: Any) -> Any:
        command = {
            "aggregate": "ts",
            "pipeline": [{"$match": {"t": {bound: BASE + 2 * WINDOW}}}, stage],
            "cursor": {},
            "comment": "rm1044",
        }
        if hint:
            command["hint"] = hint
        db.command("profile", 2)
        try:
            db.command(command)
        finally:
            db.command("profile", 0)
        return _profiled(db, "rm1044")

    rust, real = _both(rust_mongo, mongod, ask)
    assert rust == real
