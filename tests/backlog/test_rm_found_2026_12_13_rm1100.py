"""Found 2026-12-13 working RM-1100: an `$_internalSetWindowFields` behind
a wrap of `$$ROOT` with no `$sort` ahead of it."""

from __future__ import annotations

from typing import Any

import pytest

WRAP = {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}}
WINDOW = {"$_internalSetWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}}


def _window_memory(client: Any) -> list:
    client.drop_database("rm1100f")
    db = client.rm1100f
    db.d.insert_many([{"_id": k, "x": k} for k in range(1, 4)])
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": [WRAP, WINDOW], "cursor": {}},
        verbosity="executionStats",
    )
    return [
        s["maxTotalMemoryUsageBytes"] for s in reply["stages"] if "maxTotalMemoryUsageBytes" in s
    ]


@pytest.mark.backlog("RM-10005")
def test_an_unsorted_wrap_ahead_of_an_internal_window_holds_the_scanned_key(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11, three `{_id, x}` documents: the window's
    `maxTotalMemoryUsageBytes` 2352, this server 1690."""
    assert _window_memory(rust_mongo) == _window_memory(mongod)
