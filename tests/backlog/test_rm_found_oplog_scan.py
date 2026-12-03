"""Reads of `local.oplog.rs`, found 2026-12-01 in RM-688's slow regression
test, and of capped collections, found fixing them."""

from __future__ import annotations

import json
import time
from typing import Any

import pytest
from bson import Timestamp

from .conftest import mongo_answer


@pytest.mark.backlog_fixed("RM-1048")
def test_an_oplog_read_examines_only_what_it_needs(rust_mongo: Any) -> None:
    """mongod 8.2.11 starts a `ts` range at its bound, so it examines the
    entry there and the five after it, and reads the newest entry from the
    end."""
    oplog, coll = rust_mongo.local["oplog.rs"], rust_mongo.oplog_scan.c
    coll.drop()
    coll.insert_one({"_id": 0})
    ts = oplog.find_one(sort=[("$natural", -1)])["ts"]
    for i in range(1, 6):
        coll.insert_one({"_id": i})
    recent = {"ts": {"$gt": ts}, "ns": coll.full_name}

    def examined(**find: Any) -> tuple:
        reply = rust_mongo.local.command(
            {"explain": {"find": "oplog.rs", **find}, "verbosity": "executionStats"}
        )
        stats = reply["executionStats"]
        stage = stats["executionStages"]
        stage = stage.get("inputStage", stage)
        return stats["totalDocsExamined"], stage["stage"], stage.get("direction")

    newest = {"sort": {"$natural": -1}, "limit": 1}
    assert [examined(filter=recent), examined(**newest)] == [
        (6, "COLLSCAN", "forward"),
        (1, "COLLSCAN", "backward"),
    ]


#: The filters compared, made from the timestamps of the twelve inserts
#: `_oplog` makes: `gap` is one between the sixth and the seventh, and `late`
#: one whose seconds no RecordId holds.
def _filters(t: list[Timestamp], gap: Timestamp) -> dict[str, dict]:
    late = Timestamp(4_200_000_000, 1)
    return {
        "all": {},
        "gt": {"ts": {"$gt": t[6]}},
        "gte": {"ts": {"$gte": t[6]}},
        "lt": {"ts": {"$lt": t[6]}},
        "eq": {"ts": t[6]},
        "in one": {"ts": {"$in": [t[6]]}},
        "in two": {"ts": {"$in": [t[6], t[8]]}},
        "between": {"ts": {"$gt": t[3], "$lte": t[6]}},
        "inverted": {"ts": {"$gte": t[8], "$lte": t[3]}},
        "tightest": {"$and": [{"ts": {"$gte": t[6]}}, {"$and": [{"ts": {"$gt": t[3]}}]}]},
        "and ns": {"ns": "oplog_scan.c", "ts": {"$gte": t[6]}},
        "or": {"$or": [{"ts": {"$gte": t[8]}}, {"ts": {"$lte": t[0]}}]},
        "not": {"ts": {"$not": {"$lt": t[6]}}},
        "expr": {"$expr": {"$gte": ["$ts", t[6]]}},
        "gap from": {"ts": {"$gte": gap}},
        "gap to": {"ts": {"$gte": t[3], "$lte": gap}},
        "gap at": {"ts": gap},
        "late": {"ts": {"$gte": late}},
        "late wins": {"$and": [{"ts": {"$gte": t[6]}}, {"ts": {"$gte": late}}]},
        "late beside": {"ts": {"$gte": t[6], "$lte": late}},
        "zero": {"ts": {"$gte": Timestamp(0, 0)}},
        "another type": {"ts": {"$gte": 5}},
        "never": {"ts": {"$in": []}},
    }


@pytest.fixture
def quiet_rs(mongod_rs: Any) -> Any:
    """`mongod_rs` without the no-op an idle primary logs every ten seconds,
    which a count of its oplog would take in."""
    mongod_rs.admin.command({"setParameter": 1, "writePeriodicNoops": False})
    return mongod_rs


def _oplog(client: Any) -> tuple[list[Timestamp], Timestamp]:
    """Twelve inserts' entries, with a second between the sixth and the
    seventh, and a timestamp that falls between those two."""
    coll = client.oplog_scan.c
    coll.drop()
    for i in range(12):
        if i == 6:
            time.sleep(2.1)
        coll.insert_one({"_id": i})
    rows = client.local["oplog.rs"].find({"ns": coll.full_name, "op": "i"})
    t = [row["ts"] for row in rows][-12:]
    gap = Timestamp(t[5].time, t[5].inc + 500_000)
    assert t[5] < gap < t[6]
    return t, gap


_STAGE = (
    "stage",
    "direction",
    "nReturned",
    "works",
    "advanced",
    "needTime",
    "needYield",
    "isEOF",
    "docsExamined",
)


@pytest.mark.backlog_fixed("RM-1048")
def test_oplog_plans_are_bounded_and_counted_as_mongods(rust_mongo: Any, quiet_rs: Any) -> None:
    """Which predicates bound a forward scan, where it starts and stops, the
    work it waits in, and that a backward scan has neither bound nor wait.
    The two oplogs start with different entries, so a count that takes those
    in is compared by how far it is from the whole oplog's."""

    def measure(client: Any) -> dict[str, Any]:
        t, gap = _oplog(client)
        total = client.local.command({"count": "oplog.rs"})["n"]
        named = {(x.time << 32) | x.inc: f"t{i}" for i, x in enumerate(t)}
        named[(gap.time << 32) | gap.inc] = "gap"

        def stages(stage: dict) -> list:
            row: dict[str, Any] = {}
            for key in _STAGE:
                value = stage.get(key)
                # Past the twelve and the few beside them: the whole oplog.
                far = isinstance(value, int) and value > 16
                row[key] = ("total", value - total) if far else value
            for key in ("minRecord", "maxRecord"):
                if key in stage:
                    row[key] = named.get(stage[key], stage[key])
            return [row, *(stages(stage["inputStage"]) if "inputStage" in stage else [])]

        out: dict[str, Any] = {}
        for name, query in _filters(t, gap).items():
            for label, command in {
                "find": {"find": "oplog.rs", "filter": query},
                "backward": {
                    "find": "oplog.rs",
                    "filter": query,
                    "sort": {"$natural": -1},
                },
                "sorted": {"find": "oplog.rs", "filter": query, "sort": {"ts": -1}},
                "tailable": {"find": "oplog.rs", "filter": query, "tailable": True},
                "distinct": {"distinct": "oplog.rs", "key": "op", "query": query},
            }.items():
                # Every entry of a sort is two works.
                if label == "sorted" and name not in ("gt", "between", "gap at"):
                    continue
                reply = client.local.command({"explain": command, "verbosity": "executionStats"})
                out[f"{name}, {label}"] = stages(reply["executionStats"]["executionStages"])
        return out

    ours, theirs = measure(rust_mongo), measure(quiet_rs)
    different = {k: (ours[k], theirs[k]) for k in theirs if ours[k] != theirs[k]}
    assert different == {}


@pytest.mark.backlog_fixed("RM-1048")
def test_oplog_reads_return_what_mongods_do(rust_mongo: Any, quiet_rs: Any) -> None:
    """Each read that can be bounded, or stopped by its limit, returns the
    entries mongod's does, a batch at a time or all at once."""

    def measure(client: Any) -> dict[str, Any]:
        t, gap = _oplog(client)
        oplog = client.local["oplog.rs"]
        own = {"ns": "oplog_scan.c", "op": "i", "ts": {"$gte": t[0]}}

        def ids(cursor: Any) -> list:
            return [entry["o"]["_id"] for entry in cursor]

        out: dict[str, Any] = {}
        for name, query in _filters(t, gap).items():
            both = {"$and": [query, own]}
            reads = {
                "find": lambda q=both: ids(oplog.find(q)),
                "batches": lambda q=both: ids(oplog.find(q, batch_size=2)),
                "backward": lambda q=both: ids(
                    oplog.find(q, batch_size=2).sort("$natural", -1).skip(1).limit(3)
                ),
                "sorted": lambda q=both: ids(oplog.find(q).sort("ts", -1)),
                "count": lambda q=both: client.local.command({"count": "oplog.rs", "query": q})[
                    "n"
                ],
                "distinct": lambda q=both: sorted(oplog.distinct("o._id", q)),
                "aggregate": lambda q=both: ids(oplog.aggregate([{"$match": q}], batchSize=2)),
                "tailable": lambda q=both: ids(
                    client.local.command({"find": "oplog.rs", "filter": q, "tailable": True})[
                        "cursor"
                    ]["firstBatch"]
                ),
            }
            for label, read in reads.items():
                out[f"{name}, {label}"] = mongo_answer(read)
        out["hint"] = mongo_answer(lambda: list(oplog.find().hint("nope_1")))[:2]
        return out

    ours, theirs = measure(rust_mongo), measure(quiet_rs)
    assert theirs["between, find"] == ("ok", [4, 5, 6])
    assert {k: (ours[k], theirs[k]) for k in theirs if ours[k] != theirs[k]} == {}


@pytest.mark.backlog_fixed("RM-1048")
def test_an_oplog_read_itself_examines_only_what_it_needs(rust_mongo: Any, quiet_rs: Any) -> None:
    """The `Slow query` line counts what the command read, where `explain`
    could say one thing and the read do another. A forward scan's wait is a
    yield, which takes the global lock again."""

    def measure(client: Any) -> dict[str, Any]:
        t, _ = _oplog(client)
        after = {"ts": {"$gt": t[6]}}
        commands = {
            "range": {"find": "oplog.rs", "filter": after},
            "ends": {"find": "oplog.rs", "filter": {"ts": {"$gte": t[3], "$lte": t[6]}}},
            "newest": {"find": "oplog.rs", "sort": {"$natural": -1}, "limit": 1},
            "oldest": {"find": "oplog.rs", "limit": 2},
            "batch": {"find": "oplog.rs", "filter": after, "batchSize": 2},
            "count": {"count": "oplog.rs", "query": after},
            "distinct": {"distinct": "oplog.rs", "key": "op", "query": after},
            "aggregate": {"aggregate": "oplog.rs", "pipeline": [{"$match": after}], "cursor": {}},
        }
        out: dict[str, Any] = {}
        client.local.command({"profile": 0, "slowms": -1})
        try:
            for name, command in commands.items():
                mark = f"rm1048 {name} {time.time_ns()}"
                client.local.command({**command, "comment": mark})
                lines = [
                    json.loads(line)["attr"]
                    for line in client.admin.command({"getLog": "global"})["log"]
                    if mark in line and "Slow query" in line
                ]
                assert len(lines) == 1, (name, lines)
                fields = ("planSummary", "docsExamined", "numYields", "locks")
                out[name] = {f: lines[0].get(f) for f in fields}
        finally:
            client.local.command({"profile": 0, "slowms": 100})
        return out

    ours, theirs = measure(rust_mongo), measure(quiet_rs)
    assert (theirs["range"]["docsExamined"], theirs["newest"]["docsExamined"]) == (6, 1)
    assert ours == theirs


@pytest.mark.backlog_fixed("RM-1065")
def test_a_cursor_that_lost_its_place_in_a_capped_collection_dies(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """Once the document a cursor stopped at has been deleted from the front
    of a capped collection, what followed it may be gone too: mongod 8.2.11
    ends the cursor, where this server went on from the next document left
    and returned a result with a hole in it, and no error."""

    def measure(client: Any) -> dict[str, Any]:
        db = client.capped_position
        out: dict[str, Any] = {}
        match = {"$match": {"a": {"$gte": 0}}}
        cases = {
            "find": ({"find": "c", "batchSize": 2}, 6),
            "still there": ({"find": "c", "batchSize": 2}, 1),
            "just gone": ({"find": "c", "batchSize": 2}, 2),
            "filter": ({"find": "c", "filter": {"a": {"$gte": 0}}, "batchSize": 2}, 6),
            "backward": ({"find": "c", "sort": {"$natural": -1}, "batchSize": 2}, 6),
            "not started": ({"find": "c", "batchSize": 0}, 6),
            "sorted": ({"find": "c", "sort": {"a": -1}, "batchSize": 2}, 6),
            "read to its end": ({"find": "c", "batchSize": 5}, 6),
            "aggregate": ({"aggregate": "c", "pipeline": [match], "cursor": {"batchSize": 2}}, 6),
        }
        for name, (command, inserts) in cases.items():
            db.c.drop()
            db.create_collection("c", capped=True, size=4096, max=5)
            db.c.insert_many([{"_id": i, "a": i} for i in range(5)])
            cursor = db.command(command)["cursor"]
            got = [d["_id"] for d in cursor["firstBatch"]]
            db.c.insert_many([{"_id": 10 + i, "a": 10 + i} for i in range(inserts)])
            end: Any = None
            while cursor["id"] and end is None:
                more = {"getMore": cursor["id"], "collection": "c", "batchSize": 2}
                answer = mongo_answer(lambda m=more: db.command(m)["cursor"])
                if answer[0] == "err":
                    end = answer
                else:
                    cursor = answer[1]
                    got += [d["_id"] for d in cursor["nextBatch"]]
            out[name] = (got, end)
        return out

    ours, theirs = measure(rust_mongo), measure(mongod_rs)
    assert theirs["find"] == (
        [0, 1],
        (
            "err",
            136,
            "CollectionScan died due to position in capped collection being deleted. "
            "Last seen record id: RecordId(2)",
        ),
    )
    assert ours == theirs


@pytest.mark.backlog_fixed("RM-1064")
def test_a_limit_under_a_subplan_is_not_worked_at_its_end(rust_mongo: Any) -> None:
    """mongod 8.2.11's SUBPLAN finds its filled LIMIT at its end without
    working it, and this server came to do the same: the SUBPLAN worked 6
    times and the LIMIT 5 (RM-1064, fixed)."""
    coll = rust_mongo.oplog_scan.limited
    coll.drop()
    coll.insert_many([{"_id": i, "a": i} for i in range(6)])
    query = {"$or": [{"a": 1}, {"a": {"$gte": 4}}]}
    reply = rust_mongo.oplog_scan.command(
        {
            "explain": {"find": coll.name, "filter": query, "limit": 2},
            "verbosity": "executionStats",
        }
    )
    subplan = reply["executionStats"]["executionStages"]
    limit = subplan["inputStage"]
    assert [(s["stage"], s["works"]) for s in (subplan, limit)] == [("SUBPLAN", 6), ("LIMIT", 5)]
