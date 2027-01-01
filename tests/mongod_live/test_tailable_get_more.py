"""`getMore` on a cursor that waits for data: how many documents one returns,
and what happens to a cursor another client reads or kills meanwhile, against
mongod 8.2.
"""

from __future__ import annotations

import itertools
import re
import threading
import time
from typing import Any

import pytest
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same

DB = "tailable_more"


def _answer(db: Any, *command: Any, **options: Any) -> Any:
    try:
        reply = db.command(*command, **options)
    except OperationFailure as e:
        details = e.details or {}
        return e.code, details.get("codeName"), re.sub(r"\d{6,}", "N", details["errmsg"])
    if "cursor" in reply:
        return len(reply["cursor"]["nextBatch"]), bool(reply["cursor"]["id"])
    return {k: len(v) for k, v in reply.items() if k.startswith("cursors")}


def _open(db: Any, kind: str) -> tuple[int, str]:
    if kind == "stream":
        db.drop_collection("c")
        db.create_collection("c")
        reply = db.command("aggregate", "c", pipeline=[{"$changeStream": {}}], cursor={})
        return reply["cursor"]["id"], "c"
    db.drop_collection("capped")
    db.create_collection("capped", capped=True, size=1_000_000)
    db.capped.insert_many([{"_id": i} for i in range(300)])
    reply = db.command("find", "capped", tailable=True, awaitData=True)
    return reply["cursor"]["id"], "capped"


@pytest.mark.parametrize("kind", ["stream", "capped"])
@pytest.mark.parametrize("meanwhile", ["getMore", "killCursors"])
def test_a_cursor_in_use(rust_mongo: Any, mongod_rs: Any, kind: str, meanwhile: str) -> None:
    """A second `getMore` is refused, and a kill ends the first at once."""
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = client[DB]
        cursor, coll = _open(db, kind)
        seen = [_answer(db, "getMore", cursor, collection=coll, maxTimeMS=100)]
        waiting: list = []

        def wait(
            db: Any = db, cursor: int = cursor, coll: str = coll, into: list = waiting
        ) -> None:
            into.append(_answer(db, "getMore", cursor, collection=coll, maxTimeMS=20_000))

        thread = threading.Thread(target=wait)
        began = time.monotonic()
        thread.start()
        time.sleep(0.5)
        if meanwhile == "getMore":
            seen.append(_answer(db, "getMore", cursor, collection=coll, maxTimeMS=100))
        seen.append(_answer(db, "killCursors", coll, cursors=[cursor]))
        thread.join()
        assert time.monotonic() - began < 10
        seen += waiting
        seen.append(_answer(db, "getMore", cursor, collection=coll, maxTimeMS=100))
        answers.append(seen)
    same(*answers)
    assert answers[0][-2][0] == 237


def test_how_many_events_a_batch_holds(rust_mongo: Any, mongod_rs: Any) -> None:
    """All there are without a `batchSize`, and as many as asked for with one,
    however few of the writes match. The writes are single ones: read a
    thousand entries of the oplog at a time, those that match span many."""
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = client[DB]
        db.drop_collection("writes")
        db.create_collection("writes")
        reply = db.command("aggregate", "writes", pipeline=[{"$changeStream": {}}], cursor={})
        token = reply["cursor"]["postBatchResumeToken"]
        for i in range(3000):
            db.writes.insert_one({"_id": i, "k": i % 20})
        seen = {}
        for stages, first, more in itertools.product(
            ([], [{"$match": {"fullDocument.k": 7}}]),
            ({}, {"batchSize": 0}, {"batchSize": 5}),
            ({}, {"batchSize": 3}, {"batchSize": 1500}),
        ):
            pipeline = [{"$changeStream": {"resumeAfter": token}}, *stages]
            reply = db.command("aggregate", "writes", pipeline=pipeline, cursor=first)
            cursor = reply["cursor"]
            sizes = [len(cursor["firstBatch"])]
            for _ in range(3):
                reply = db.command(
                    "getMore", cursor["id"], collection="writes", maxTimeMS=50, **more
                )
                sizes.append(len(reply["cursor"]["nextBatch"]))
            seen[f"{stages} {first} {more}"] = sizes
        answers.append(seen)
    same(*answers)


def test_large_events_are_read_a_batch_at_a_time(rust_mongo: Any, mongod_rs: Any) -> None:
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = client[DB]
        cursor, coll = _open(db, "stream")
        for i in range(70):
            db[coll].insert_one({"_id": i, "a": "x" * 500_000})
        answers.append(
            [_answer(db, "getMore", cursor, collection=coll, maxTimeMS=100) for _ in range(4)]
        )
    same(*answers)
    assert answers[0] == [(33, True), (33, True), (4, True), (0, True)]
