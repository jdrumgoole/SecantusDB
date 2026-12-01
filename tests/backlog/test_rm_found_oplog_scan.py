"""Reads of `local.oplog.rs`, found 2026-12-01 in RM-688's slow regression
test."""

from __future__ import annotations

from typing import Any

import pytest


@pytest.mark.backlog("RM-1048")
def test_an_oplog_read_examines_only_what_it_needs(rust_mongo: Any) -> None:
    """mongod 8.2.11 starts a `ts` range at its bound, so it examines the
    entry there and the five after it, and reads the newest entry from the
    end. This server reads the whole oplog for both."""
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
