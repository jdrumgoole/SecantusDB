"""Found 2026-12-09 working RM-893: the sort-key metadata mongod's query
layer attaches to each document when a later stage ranks, where a stage
holds the document's root."""

from __future__ import annotations

from typing import Any

import pytest

RANK = {"$setWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}}
WRAP = {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}}
FIGURES = ("totalDataSizeSortedBytesEstimate", "maxTotalMemoryUsageBytes")


def _figures(client: Any, pipeline: list, n: int = 1) -> list:
    """The pipeline's blocking stages and their memory figures, at
    `executionStats`, over `n` `{_id, x}` documents."""
    client.drop_database("rm893f")
    db = client.rm893f
    db.d.insert_many([{"_id": k, "x": k} for k in range(1, n + 1)])
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": pipeline, "cursor": {}},
        verbosity="executionStats",
    )
    return [
        (next(iter(stage)), {k: stage[k] for k in FIGURES if k in stage})
        for stage in reply["stages"]
        if any(k in stage for k in FIGURES)
    ]


@pytest.mark.backlog_fixed("RM-893")
def test_a_wrap_from_a_scan_holds_the_empty_patterns_key(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 (`SORT_KEY_GENERATOR <- COLLSCAN`): one wrapped
    document's window `$sort` 952 and window 1288; a leading `$addFields`
    1080 / 1416; a `$group` ahead attaches none, 753 / 1089."""
    for pipeline in (
        [WRAP, RANK],
        [{"$match": {"x": {"$gt": 0}}}, {"$sort": {"x": -1}}, WRAP, RANK],
        [{"$addFields": {"y": 1}}, WRAP, RANK],
        [{"$group": {"_id": "$_id", "x": {"$first": "$x"}}}, WRAP, RANK],
        [{"$replaceWith": {"docs": "$$ROOT"}}, RANK],
    ):
        assert _figures(rust_mongo, pipeline, 3) == _figures(mongod, pipeline, 3), pipeline


@pytest.mark.backlog_fixed("RM-1098")
def test_a_window_behind_an_inhibit_reports_its_memory(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11: the window reports `maxTotalMemoryUsageBytes` 977,
    this server 0."""
    pipeline = [{"$_internalInhibitOptimization": {}}, WRAP, RANK]
    assert _figures(rust_mongo, pipeline) == _figures(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-1099")
def test_an_added_field_set_to_root_holds_the_scanned_sort_key(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: `$addFields: {docs: "$$ROOT"}` before a ranking
    window, `$sort` 968 for one document (657 without the key the query
    attaches to each scanned document, 311 bytes); the same for `$$CURRENT`,
    a field holding it in an array, a document or a dotted path, and a
    second `$addFields` that holds the first's."""
    for pipeline in (
        [{"$addFields": {"docs": "$$ROOT"}}, RANK],
        [{"$addFields": {"docs": "$$CURRENT"}}, RANK],
        [{"$addFields": {"docs": ["$$ROOT"]}}, RANK],
        [{"$addFields": {"docs": {"a": "$$ROOT"}}}, RANK],
        [{"$addFields": {"a.b": "$$ROOT"}}, RANK],
        [{"$addFields": {"a": "$$ROOT"}}, {"$addFields": {"b": "$$ROOT"}}, RANK],
        [
            {"$addFields": {"docs": "$$ROOT"}},
            {"$sort": {"x": 1}},
            {"$project": {"k": {"$meta": "sortKey"}}},
        ],
    ):
        assert _figures(rust_mongo, pipeline, 2) == _figures(mongod, pipeline, 2), pipeline


@pytest.mark.backlog_fixed("RM-1099")
def test_a_wrap_a_sort_and_a_sort_key_read_hold_the_scanned_sort_key(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: behind a wrap a `$sort` and a `{$meta: "sortKey"}`
    read follow (`[{$replaceRoot: {newRoot: {docs: "$$ROOT"}}}, {$sort:
    {"docs.x": 1}}, {$project: {k: {$meta: "sortKey"}}}]`, two documents):
    `$sort` 1984, this server 1362 until the wrapped root held the
    query's key."""
    pipeline = [WRAP, {"$sort": {"docs.x": 1}}, {"$project": {"k": {"$meta": "sortKey"}}}]
    assert _figures(rust_mongo, pipeline, 2) == _figures(mongod, pipeline, 2)


@pytest.mark.backlog_fixed("RM-1099")
def test_a_project_field_set_to_root_holds_the_scanned_sort_key(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: `$project: {docs: "$$ROOT"}` before a ranking window,
    `$sort` 769 (this server 424)."""
    pipeline = [{"$project": {"docs": "$$ROOT"}}, RANK]
    assert _figures(rust_mongo, pipeline, 2) == _figures(mongod, pipeline, 2)
