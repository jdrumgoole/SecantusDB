"""A gap found diagnosing a mongod_live failure on PR #3139 (2026-11-28):
mongod 8.2.11 sizes a batched delete's batches by the server parameters
`batchedDeletesTargetBatchDocs` (10) and `batchedDeletesTargetBatchTimeMS`
(5), which `getParameter` and `setParameter` take, and writes each batch it
commits as one oplog entry: an `applyOps` of its deletes, or, for a batch
of one, a plain `d` entry. This server knew neither parameter. Fixed with
RM-896, whose tests (`test_rm_found_rm740.py`) cover the targets in full.

The reference is mongod, asked live (`mongod_rs`, a single-node replica
set, for its oplog); the Rust server is `secantusd-mdb` (`rust_mongo`).
"""

from __future__ import annotations

from typing import Any

import pytest
from pymongo.errors import OperationFailure

DB = "rm_found_batched_delete_params"


def _admin(client: Any, command: dict, key: str = "ok") -> Any:
    """The command's `key`, or the error it was refused with: a server that
    knows neither parameter answers with an error, which the comparison
    shows rather than ending the test before it."""
    try:
        return client.admin.command(command)[key]
    except OperationFailure as e:
        return f"error {e.code} {e.details.get('codeName')}"


def _oplog_of_a_delete_in_batches_of_three(client: Any) -> dict:
    db = client[DB]
    db.drop_collection("c")
    db.c.insert_many([{"_id": i, "a": i} for i in range(10)])
    out: dict = {
        "defaults": {
            k: _admin(client, {"getParameter": 1, k: 1}, k)
            for k in ("batchedDeletesTargetBatchDocs", "batchedDeletesTargetBatchTimeMS")
        }
    }
    since = next(client["local"]["oplog.rs"].find().sort("$natural", -1).limit(1))["ts"]
    _admin(client, {"setParameter": 1, "batchedDeletesTargetBatchTimeMS": 0})
    out["set"] = _admin(client, {"setParameter": 1, "batchedDeletesTargetBatchDocs": 3})
    try:
        out["n"] = db.command({"delete": "c", "deletes": [{"q": {"a": {"$gte": 6}}, "limit": 0}]})[
            "n"
        ]
    finally:
        _admin(client, {"setParameter": 1, "batchedDeletesTargetBatchDocs": 10})
        _admin(client, {"setParameter": 1, "batchedDeletesTargetBatchTimeMS": 5})
        client.drop_database(DB)
    entries = client["local"]["oplog.rs"].find(
        {
            "ts": {"$gt": since},
            "$or": [{"op": "d", "ns": f"{DB}.c"}, {"op": "c", "o.applyOps.ns": f"{DB}.c"}],
        }
    )
    out["entries"] = [
        ["d", e["o"]["_id"]]
        if e["op"] == "d"
        else ["applyOps", [o["o"]["_id"] for o in e["o"]["applyOps"] if o["op"] == "d"]]
        for e in entries.sort("$natural", 1)
    ]
    return out


@pytest.mark.backlog_fixed("RM-848")
def test_a_batched_delete_commits_batches_of_its_target_size(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 (measured 2026-11-28): with
    `batchedDeletesTargetBatchDocs` set to 3, a deleteMany of `_id` 6 to 9
    writes `applyOps` of 8, 7, 6 and then a plain `d` of 9. This server
    answered `getParameter` of either parameter with InvalidOptions. The time
    target is off, so a loaded machine cannot cut a batch short."""
    theirs = _oplog_of_a_delete_in_batches_of_three(mongod_rs)
    assert theirs["entries"] == [["applyOps", [8, 7, 6]], ["d", 9]], theirs
    assert _oplog_of_a_delete_in_batches_of_three(rust_mongo) == theirs
