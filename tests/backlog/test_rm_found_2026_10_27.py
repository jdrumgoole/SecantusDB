"""Gap tests for the divergences found on 2026-10-27 while making a kill
interrupt the operation it names (RM-313): what a multi-document write that
stops part-way leaves written.

The reference is mongod 8.2.11, asked live (`mongod_rs`, a one-member
replica set); the Rust server is `secantusd-mdb` (`rust_mongo`).
"""

from __future__ import annotations

import os
import threading
import time
import uuid
from typing import Any

import pytest
from bson import Binary

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.test_interrupts import DB, SLOW, Slow

SEEN: dict[str, Any] = {}


def _fails_part_way(client: Any) -> tuple:
    """An updateMany whose filter divides by zero on the third of five
    documents: its answer, and which documents it updated."""
    db = client["rm322"]
    db.drop_collection("c")
    db.c.insert_many([{"_id": i, "d": 0 if i == 2 else 1, "n": 0} for i in range(5)])
    command = {
        "update": "c",
        "updates": [
            {
                "q": {"$expr": {"$gt": [{"$divide": [1, "$d"]}, 0]}},
                "u": {"$inc": {"n": 1}},
                "multi": True,
            }
        ],
    }
    reply = mongo_answer(lambda: db.command(command))
    if reply[0] == "ok":
        reply = (
            "ok",
            {k: v for k, v in reply[1].items() if k in ("n", "nModified", "writeErrors")},
        )
    return reply, sorted((d["_id"], d["n"]) for d in db.c.find())


@pytest.mark.backlog_fixed("RM-322")
def test_an_update_many_failing_part_way_keeps_the_documents_before(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 updates each document as its scan reaches it, so an
    updateMany whose filter fails on the third of five documents has
    updated the first two, though it answers `n: 0` with the error. This
    server tested every document before writing any, and updated none."""
    theirs = _fails_part_way(mongod_rs)
    assert theirs[1] == [(0, 1), (1, 1), (2, 0), (3, 0), (4, 0)], theirs
    assert _fails_part_way(rust_mongo) == theirs


def _delete_fails_at(client: Any, at: int) -> tuple:
    """A deleteMany of 40 documents whose filter divides by zero on
    document `at`: its error codes, and how many documents are left."""
    db = client["rm322"]
    db.drop_collection("c")
    db.c.insert_many([{"_id": i, "d": 0 if i == at else 1} for i in range(40)])
    command = {
        "delete": "c",
        "deletes": [{"q": {"$expr": {"$gt": [{"$divide": [1, "$d"]}, 0]}}, "limit": 0}],
    }
    reply = db.command(command)
    return [e["code"] for e in reply.get("writeErrors", [])], db.c.count_documents({})


@pytest.mark.backlog_fixed("RM-322")
def test_a_delete_many_failing_part_way_keeps_the_batches_before(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 deletes a deleteMany's documents ten at a time as its
    scan finds them, so one whose filter fails on the 25th document has
    deleted the first 20, on the 11th the first 10, and on the 10th none.
    This server tested every document before deleting any, and deleted
    none."""
    for at, left in ((24, 20), (10, 30), (9, 40)):
        theirs = _delete_fails_at(mongod_rs, at)
        assert theirs == ([2], left), (at, theirs)
        assert _delete_fails_at(rust_mongo, at) == theirs, at


def _delete_many_killed(client: Any, clustered: bool = False) -> tuple:
    """A deleteMany of 100 slow documents (in a collection clustered by
    `_id` when `clustered`), its session killed 1.5 s in: its answer, and
    whether it had deleted any."""
    slow = Slow(client)
    slow.seed(100, 0.04)
    if clustered:
        docs = slow.run({"find": "c", "batchSize": 1000})["cursor"]["firstBatch"]
        slow.run({"drop": "c"})
        slow.run({"create": "c", "clusteredIndex": {"key": {"_id": 1}, "unique": True}})
        slow.run({"insert": "c", "documents": docs})
    lsid = {"id": Binary(uuid.uuid4().bytes, 4)}
    command = {"delete": "c", "deletes": [{"q": SLOW, "limit": 0}], "lsid": lsid}
    replies: list = []
    thread = threading.Thread(target=lambda: replies.append(slow.run(command)), daemon=True)
    thread.start()
    # 1.5 s from when the delete runs: on a loaded box the request can land
    # after a kill timed from the thread's start, which then kills nothing
    # and the delete runs to its end (the RM gate, 2026-11-10).
    running = {
        "aggregate": 1,
        "pipeline": [{"$currentOp": {}}, {"$match": {"ns": f"{DB}.c"}}],
        "cursor": {},
    }
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if slow.run(running, db="admin")["cursor"]["firstBatch"]:
            break
        time.sleep(0.05)
    time.sleep(1.5)
    slow.kill("killSessions", lsid, {})
    thread.join(120)
    assert replies, "the delete never answered"
    left, _ = slow.state()
    return replies[0].get("code"), left < 100


@pytest.mark.backlog_fixed("RM-323")
def test_a_killed_delete_many_keeps_the_batches_it_deleted(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 deletes a deleteMany's documents a batch at a time as
    its scan finds them, so one killed 1.5 s into 100 slow documents has
    deleted some (20, measured 2026-10-27). This server read and tested
    every document before it deleted one, and a kill there left nothing
    deleted."""
    theirs = _delete_many_killed(mongod_rs)
    assert theirs == (11601, True), theirs
    assert _delete_many_killed(rust_mongo) == theirs


def _update_many_out_of_time(client: Any, clustered: bool = False) -> tuple:
    """An updateMany of 100,000 plain documents (in a collection clustered
    by `_id` when `clustered`) with `maxTimeMS: 30`: its error code, and
    whether it had updated any."""
    db = client["rm323"]
    db.drop_collection("c")
    if clustered:
        db.create_collection("c", clusteredIndex={"key": {"_id": 1}, "unique": True})
    for start in range(0, 100_000, 10_000):
        db.c.insert_many([{"_id": i, "k": i % 7, "n": 0} for i in range(start, start + 10_000)])
    command = {
        "update": "c",
        "updates": [{"q": {"k": {"$gte": 0}}, "u": {"$inc": {"n": 1}}, "multi": True}],
        "maxTimeMS": 30,
    }
    answer = mongo_answer(lambda: db.command(command))
    updated = db.c.count_documents({"n": 1})
    # For an assertion's message: what decided the answer, should it differ
    # on a loaded machine (RM-390's regression, RM gate 2026-11-23).
    SEEN[type(client).__name__ + str(id(client))] = {
        "clustered": clustered,
        "answer": answer,
        "updated": updated,
        # Windows has no load average to record.
        "loadavg": os.getloadavg() if hasattr(os, "getloadavg") else None,
    }
    return answer[:2], 0 < updated < 100_000


@pytest.mark.backlog_fixed("RM-323")
def test_an_update_many_out_of_time_keeps_the_documents_it_updated(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 updates documents as its scan reads them, so an
    updateMany whose `maxTimeMS` runs out part-way has updated some (1,536
    of 200,000 at 5 ms, measured 2026-10-27). This server read every
    candidate before it tested or wrote one, and a budget spent in that
    read left nothing updated."""
    theirs = _update_many_out_of_time(mongod_rs)
    assert theirs == (("err", 50), True), theirs
    assert _update_many_out_of_time(rust_mongo) == theirs


@pytest.mark.backlog_fixed("RM-390")
def test_an_update_many_of_a_clustered_collection_out_of_time_keeps_its_updates(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 updates a clustered collection's documents as its scan
    reads them, as it does any collection's, so an updateMany whose
    `maxTimeMS` runs out part-way has updated some (measured 2026-11-07).
    A plan this server's write could not stream -- a clustered or
    time-series collection -- left the update to read every candidate
    before it tested or wrote one, and a budget spent in that read left
    nothing updated. The store's candidates are now read a page at a time,
    each written before the next is read."""
    theirs = _update_many_out_of_time(mongod_rs, clustered=True)
    assert theirs == (("err", 50), True), (theirs, SEEN)
    assert _update_many_out_of_time(rust_mongo, clustered=True) == theirs, SEEN


def _running_bulk_write(client: Any) -> list:
    """How `$currentOp` lists a running one-op `bulkWrite`: `op`, `ns` and
    the command's first field."""
    slow = Slow(client)
    slow.seed(1, 1.5)
    lsid = {"id": Binary(uuid.uuid4().bytes, 4)}
    command = {
        "bulkWrite": 1,
        "ops": [{"update": 0, "filter": SLOW, "updateMods": {"$inc": {"n": 1}}}],
        "nsInfo": [{"ns": "live_interrupts.c"}],
        "lsid": lsid,
    }
    thread = threading.Thread(target=lambda: slow.run(command, db="admin"), daemon=True)
    thread.start()
    time.sleep(0.5)
    listed = {"$or": [{"op": "bulkWrite"}, {"command.bulkWrite": 1}]}
    ops = slow.run(
        {"aggregate": 1, "pipeline": [{"$currentOp": {}}, {"$match": listed}], "cursor": {}},
        db="admin",
    )["cursor"]["firstBatch"]
    thread.join(60)
    return [(o.get("op"), o.get("ns"), next(iter(o.get("command", {})), None)) for o in ops]


@pytest.mark.backlog_fixed("RM-324")
def test_current_op_lists_a_bulk_write_under_its_op(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 lists a running `bulkWrite` as op `bulkWrite`, under
    the namespace and command of the op it is running (measured
    2026-10-27). This server listed the whole command, as `command` on
    `admin.$cmd`."""
    theirs = _running_bulk_write(mongod_rs)
    assert theirs == [("bulkWrite", "live_interrupts.c", "update")], theirs
    assert _running_bulk_write(rust_mongo) == theirs
