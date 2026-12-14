"""Found 2026-12-13 working RM-1100: an `$_internalSetWindowFields` behind
a wrap of `$$ROOT` with no `$sort` ahead of it."""

from __future__ import annotations

from typing import Any

import pytest

WRAP = {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}}
WINDOW = {"$_internalSetWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}}


def _window_memory(client: Any, pipeline: list | None = None, n: int = 3) -> list:
    client.drop_database("rm1100f")
    db = client.rm1100f
    db.d.insert_many([{"_id": k, "x": k} for k in range(1, n + 1)])
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": pipeline or [WRAP, WINDOW], "cursor": {}},
        verbosity="executionStats",
    )
    return [
        s["maxTotalMemoryUsageBytes"] for s in reply["stages"] if "maxTotalMemoryUsageBytes" in s
    ]


@pytest.mark.backlog_fixed("RM-10005")
def test_an_unsorted_wrap_ahead_of_an_internal_window_holds_the_scanned_key(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11, three `{_id, x}` documents: the window's
    `maxTotalMemoryUsageBytes` 2352 (macOS; Linux 8.2.12 2384, its `$rank` 32
    bytes heavier), this server 1690 until a new root
    copied the metadata of the root it wraps (`ReplaceRootTransformation`
    calls `copyMetaDataFrom`): each wrap level holds the key the query
    attached once more."""
    assert _window_memory(rust_mongo) == _window_memory(mongod)


@pytest.mark.backlog_fixed("RM-10005")
def test_each_wrap_level_and_an_array_key_hold_the_key_once_more(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: a document holds the sort key once for each wrap
    around it, and the rank holds one more (a two-field `$sort`'s key is
    an array, which makes the copies show: 1464 against 1248 for a
    one-field key, one document)."""
    sort_x = {"$sort": {"x": 1}}
    for pipeline in (
        [WRAP, WRAP, WINDOW],
        [{"$replaceWith": {"docs": "$$ROOT"}}, WINDOW],
        [{"$replaceRoot": {"newRoot": {"docs": "$$ROOT", "z": 1}}}, WINDOW],
        [sort_x, WRAP, WRAP, WINDOW],
        [{"$sort": {"x": 1, "_id": 1}}, WRAP, WINDOW],
        [{"$sort": {"x": 1, "_id": 1}}, WRAP, WRAP, WINDOW],
    ):
        for n in (1, 3):
            assert _window_memory(rust_mongo, pipeline, n) == _window_memory(mongod, pipeline, n), (
                pipeline,
                n,
            )
