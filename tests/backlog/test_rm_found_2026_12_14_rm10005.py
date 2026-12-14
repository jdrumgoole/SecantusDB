"""Found 2026-12-14 working RM-10005: what an `$addFields` ahead of an
unsorted `$_internalSetWindowFields` holds."""

from __future__ import annotations

from typing import Any

import pytest

WINDOW = {"$_internalSetWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}}


def _window_memory(client: Any, pipeline: list, n: int) -> list:
    client.drop_database("rm10005f")
    db = client.rm10005f
    db.d.insert_many([{"_id": k, "x": k} for k in range(1, n + 1)])
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": pipeline, "cursor": {}},
        verbosity="executionStats",
    )
    return [
        s["maxTotalMemoryUsageBytes"] for s in reply["stages"] if "maxTotalMemoryUsageBytes" in s
    ]


@pytest.mark.backlog_fixed("RM-10006")
def test_an_added_field_ahead_of_an_unsorted_internal_window_holds_the_key(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11, one `{_id, x}` document: the window's
    `maxTotalMemoryUsageBytes` 948 behind `$addFields: {y: 1}`, this
    server 637."""
    for pipeline in (
        [{"$addFields": {"y": 1}}, WINDOW],
        [{"$project": {"docs": "$$ROOT"}}, WINDOW],
    ):
        for n in (1, 2):
            assert _window_memory(rust_mongo, pipeline, n) == _window_memory(mongod, pipeline, n), (
                pipeline,
                n,
            )
