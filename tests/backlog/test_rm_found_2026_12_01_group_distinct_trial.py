"""A gap found building RM-856's `metrics.query.multiPlanner` (2026-12-01):
an aggregate whose `$group` mongod answers from a DISTINCT_SCAN tries its
candidate scans and caches the winner; this server explains the same
winner and the same rejected plan, but the aggregate itself runs no trial
and writes no plan cache entry.

The reference is mongod, asked live (`mongod_rs`); the Rust server is
`secantusd-mdb` (`rust_mongo`).
"""

from __future__ import annotations

from typing import Any

import pytest

_PIPELINE = [{"$sort": {"a": 1}}, {"$group": {"_id": "$a", "f": {"$first": "$b"}}}]


def _trials(client: Any) -> tuple[int, int, int, int]:
    multi = client.admin.command("serverStatus")["metrics"]["query"]["multiPlanner"]
    return (
        multi["classicCount"],
        multi["classicNumPlans"],
        multi["classicWorks"],
        multi["stoppingCondition"]["hitResultsLimit"],
    )


def _runs(client: Any, fields: tuple[str, ...] = ("isActive", "works")) -> tuple[list, list]:
    """What three runs of the aggregate add to the trial counters, and the
    `fields` of the plan cache entries they leave."""
    db = client["rm_found_group_distinct_trial"]
    try:
        db.drop_collection("c")
        db.c.insert_many([{"_id": i, "a": i, "b": i % 7} for i in range(500)])
        db.c.create_index("a")
        db.c.create_index([("a", 1), ("b", 1)])
        moved = []
        for _ in range(3):
            before = _trials(client)
            list(db.c.aggregate(_PIPELINE))
            moved.append([a - b for a, b in zip(_trials(client), before, strict=True)])
        cached = [
            tuple(e.get(f) for f in fields) for e in db.c.aggregate([{"$planCacheStats": {}}])
        ]
    finally:
        client.drop_database("rm_found_group_distinct_trial")
    return moved, cached


@pytest.mark.backlog_fixed("RM-989")
def test_a_group_answered_by_a_distinct_scan_tries_and_caches_its_plan(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 (2026-12-01): the first two runs each try the two
    DISTINCT_SCANs (`a_1`, `a_1_b_1`), 202 works, both stopping at 101
    groups; the third runs the cached plan, now active at 101 works. This
    server's runs tried nothing and cached nothing until RM-989."""
    theirs = _runs(mongod_rs)
    assert theirs == ([[1, 2, 202, 2], [1, 2, 202, 2], [0, 0, 0, 0]], [(True, 101)]), theirs
    assert _runs(rust_mongo) == theirs


@pytest.mark.backlog_fixed("RM-1088")
def test_a_distinct_scan_groups_cache_entry_sizes_as_mongod(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 (2026-12-06, macOS arm64) lists the entry with an
    `estimatedSizeBytes` (2260); this server's had none until RM-1088."""
    fields = ("planCacheKey", "estimatedSizeBytes")
    theirs = _runs(mongod_rs, fields)[1]
    assert theirs and theirs[0][1] is not None, theirs
    assert _runs(rust_mongo, fields)[1] == theirs
