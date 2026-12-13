"""Found 2026-12-09 working RM-830: an `$_internalSetWindowFields` straight
behind a `$sort` and a wrap of `$$ROOT`, the shape a `$rankFusion` input
runs, and the stages after it."""

from __future__ import annotations

from typing import Any

import pytest

PIPELINE = [
    {"$sort": {"x": 1}},
    {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}},
    {"$_internalSetWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}},
    {"$group": {"_id": "$docs._id", "docs": {"$first": "$docs"}, "s": {"$max": "$r"}}},
    {"$sort": {"s": -1, "_id": 1}},
]

FIGURES = (
    "maxTotalMemoryUsageBytes",
    "maxAccumulatorMemoryUsageBytes",
    "totalOutputDataSizeBytes",
    "totalDataSizeSortedBytesEstimate",
)


def _figures(client: Any) -> list:
    client.drop_database("rm830g")
    db = client.rm830g
    db.d.insert_many([{"_id": n, "x": n} for n in range(1, 7)])
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": PIPELINE, "cursor": {}},
        verbosity="executionStats",
    )
    return [
        (next(iter(stage)), {k: stage[k] for k in FIGURES if k in stage})
        for stage in reply["stages"]
        if any(k in stage for k in FIGURES)
    ]


@pytest.mark.backlog_fixed("RM-1100")
def test_an_internal_window_behind_a_sorted_wrap_sizes_it_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: window `maxTotalMemoryUsageBytes` 2152, group `docs`
    3096, the last `$sort` 4470; this server 1158, 1470 and 2844."""
    assert _figures(rust_mongo) == _figures(mongod)
