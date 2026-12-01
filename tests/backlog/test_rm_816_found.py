"""Found while fixing RM-816: gaps `explain` had outside a clustered write.

Every answer is mongod's own, read live (8.2.11, 2026-11-30).
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest


@pytest.mark.backlog_fixed("RM-915")
def test_a_collated_string_id_bounds_the_clustered_scan(rust_mongo: Any, mongod: Any) -> None:
    """A string under a collation the table does not have bounds the scan to
    the strings; this server scanned the whole collection."""

    def read(client: Any) -> tuple:
        db = client[f"cl_{uuid.uuid4().hex[:12]}"]
        spec = {"key": {"_id": 1}, "unique": True}
        db.create_collection("c", clusteredIndex=spec)
        db.c.insert_many([{"_id": "a"}, {"_id": "b"}, {"_id": 1}])
        find = {"find": "c", "filter": {"_id": "a"}, "collation": {"locale": "en"}}
        plan = db.command({"explain": find, "verbosity": "queryPlanner"})
        win = plan["queryPlanner"]["winningPlan"]
        return win["stage"], win.get("minRecord"), win.get("maxRecord")

    expected = read(mongod)
    assert expected == ("CLUSTERED_IXSCAN", "", {}), expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-916")
def test_a_contested_count_counts_its_winner_once(rust_mongo: Any, mongod: Any) -> None:
    def read(client: Any) -> dict:
        db = client[f"ct_{uuid.uuid4().hex[:12]}"]
        db.c.insert_many([{"_id": i, "x": i % 7, "y": i % 50} for i in range(200)])
        db.c.create_index("x")
        db.c.create_index("y")
        count = {"count": "c", "query": {"x": 1, "y": {"$gt": 20}}}
        e = db.command({"explain": count, "verbosity": "executionStats"})
        stats = e["executionStats"]
        return {
            "rejected": [p["stage"] for p in e["queryPlanner"]["rejectedPlans"]],
            "n": stats["nReturned"],
            "keys": stats["totalKeysExamined"],
            "docs": stats["totalDocsExamined"],
        }

    expected = read(mongod)
    assert expected == {"rejected": ["COUNT"], "n": 0, "keys": 29, "docs": 29}, expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-917")
@pytest.mark.parametrize(
    "command",
    [
        {"count": "c", "query": {"x": 1}},
        {"update": "c", "updates": [{"q": {"x": 1}, "u": {"$set": {"z": 1}}}]},
        {"delete": "c", "deletes": [{"q": {"x": 1}, "limit": 0}]},
    ],
    ids=["count", "update", "delete"],
)
def test_a_count_and_a_write_report_their_works(
    rust_mongo: Any, mongod: Any, command: dict
) -> None:
    def read(client: Any) -> list:
        db = client[f"wk_{uuid.uuid4().hex[:12]}"]
        db.c.insert_many([{"_id": i, "x": i} for i in range(5)])
        e = db.command({"explain": command, "verbosity": "executionStats"})
        top = e["executionStats"]["executionStages"]
        return [(s.get("works"), s.get("advanced")) for s in (top, top["inputStage"])]

    expected = read(mongod)
    assert all(works is not None for works, _ in expected), expected
    assert read(rust_mongo) == expected
