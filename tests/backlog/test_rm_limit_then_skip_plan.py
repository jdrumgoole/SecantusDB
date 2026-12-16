"""The plan of an aggregate whose `$skip` takes every document a `$limit` ahead
of it passes, as mongod 8.2.11 runs it (2026-12-15, found with RM-1101)."""

from __future__ import annotations

import re
from typing import Any

import pytest

from tests.backlog.conftest import only_on


def _stages(plan: dict) -> list:
    out = []
    # A plan the slot-based engine runs wraps the classic one.
    plan = plan.get("queryPlan", plan)
    while plan:
        out.append((plan["stage"], plan.get("limitAmount", plan.get("skipAmount"))))
        plan = plan.get("inputStage")
    return out


def _plan(client: Any, pipeline: list) -> tuple[list, int]:
    client.drop_database("limit_skip_plan")
    c = client.limit_skip_plan.c
    c.insert_many([{"_id": i, "x": i, "y": i % 7} for i in range(40)])
    c.create_index("y")
    e = c.database.command(
        "explain",
        {"aggregate": c.name, "pipeline": pipeline, "cursor": {}},
        verbosity="executionStats",
    )
    cursor = e["stages"][0]["$cursor"] if "stages" in e else e
    return (
        _stages(cursor["queryPlanner"]["winningPlan"]),
        cursor["executionStats"]["totalDocsExamined"],
    )


def _slots(client: Any, pipeline: list) -> tuple[str, str] | None:
    """The slot-based plan a stage mongod's slot-based engine takes prints
    (its environment and stages, less the collection's UUID)."""
    client.drop_database("limit_skip_plan")
    c = client.limit_skip_plan.c
    c.insert_many([{"_id": i, "x": i, "y": i % 7} for i in range(40)])
    c.create_index("y")
    client.limit_skip_plan.o.insert_many([{"_id": i, "k": i} for i in range(10)])
    e = c.database.command("explain", {"aggregate": c.name, "pipeline": pipeline, "cursor": {}})
    cursor = e["stages"][0]["$cursor"] if "stages" in e else e
    w = cursor["queryPlanner"]["winningPlan"].get("slotBasedPlan")
    if w is None:
        return None
    return (w["slots"], re.sub(r'@"[0-9a-f-]+"', "@U", w["stages"]))


@pytest.mark.backlog_fixed("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$limit": 5}, {"$skip": 5}],
        [{"$limit": 5}, {"$skip": 7}],
        [{"$limit": 5}, {"$skip": 50}],
        [{"$limit": 5}, {"$skip": 3}],
        [{"$limit": 5}, {"$skip": 2}, {"$skip": 4}],
        [{"$limit": 5}, {"$skip": 9}, {"$limit": 3}],
        [{"$skip": 2}, {"$limit": 5}, {"$skip": 5}],
        [{"$limit": 5}, {"$skip": 2}, {"$limit": 2}, {"$skip": 2}],
        [{"$match": {"y": 3}}, {"$limit": 2}, {"$skip": 9}],
        [{"$sort": {"y": 1}}, {"$limit": 2}, {"$skip": 9}],
        [{"$sort": {"x": -1}}, {"$limit": 5}, {"$skip": 9}],
        [{"$limit": 5}, {"$skip": 9}, {"$sort": {"x": 1}}],
        [{"$limit": 5}, {"$skip": 9}, {"$match": {"y": 1}}],
        [{"$project": {"x": 1}}, {"$limit": 5}, {"$skip": 9}],
    ],
)
def test_a_skip_past_a_limit_explains_as_a_limit_of_0_over_a_skip(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """`[{$limit: 5}, {$skip: n}]` is `LIMIT` 0 over `SKIP` of the smaller of
    the two over the scan, which examines nothing (a `$sort` ahead keeps its
    `SORT` and loses the `LIMIT`, and reads every document); this server
    skipped more documents than the collection holds, and examined all 40."""
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$limit": 5}, {"$skip": 9}, {"$group": {"_id": "$x"}}],
        [{"$limit": 5}, {"$skip": 9}, {"$group": {"_id": "$x", "s": {"$sum": "$y"}}}],
        [{"$limit": 5}, {"$skip": 2}, {"$group": {"_id": "$x"}}],
        [{"$skip": 2}, {"$limit": 5}, {"$skip": 5}, {"$group": {"_id": "$x"}}],
        [{"$limit": 5}, {"$skip": 9}, {"$count": "n"}],
        [{"$limit": 5}, {"$skip": 5}, {"$group": {"_id": None, "n": {"$sum": 1}}}],
        [
            {"$limit": 5},
            {"$skip": 9},
            {"$lookup": {"from": "o", "localField": "x", "foreignField": "k", "as": "j"}},
        ],
    ],
)
def test_a_skip_past_a_limit_in_front_of_a_group_explains_as_a_limit_of_0_over_a_skip(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """In front of a stage mongod's slot-based engine takes, the plan is
    `LIMIT` 0 over `SKIP` 5 over the scan, which examines the 5 documents
    the limit lets through; this server printed a `SKIP` of
    2305843009213693951 and examined all 40 (fixed 2026-12-15)."""
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)
    assert _slots(rust_mongo, pipeline) == _slots(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {"y": 3}}, {"$limit": 2}, {"$skip": 9}, {"$group": {"_id": "$x"}}],
        [{"$match": {"y": 3}}, {"$limit": 2}, {"$skip": 9}, {"$count": "n"}],
        [{"$match": {"y": 3}}, {"$limit": 5}, {"$skip": 2}, {"$group": {"_id": "$x"}}],
        [{"$match": {"y": 3}}, {"$limit": 5}, {"$skip": 2}, {"$count": "n"}],
        [{"$match": {"y": 3}}, {"$limit": 5}, {"$group": {"_id": "$x"}}],
        [{"$match": {"y": 3}}, {"$limit": 5}, {"$count": "n"}],
        [{"$match": {"y": 3}}, {"$skip": 2}, {"$group": {"_id": "$x"}}],
        [{"$match": {"y": 3}}, {"$skip": 2}, {"$count": "n"}],
        [
            {"$match": {"y": 3}},
            {"$limit": 5},
            {"$skip": 2},
            {"$group": {"_id": "$x", "s": {"$sum": "$y"}}},
        ],
        [
            {"$match": {"y": 3}},
            {"$limit": 5},
            {"$skip": 2},
            {"$group": {"_id": None, "n": {"$sum": 1}}},
        ],
        [{"$match": {"y": {"$gt": 3}}}, {"$limit": 5}, {"$skip": 2}, {"$group": {"_id": "$x"}}],
    ],
)
def test_a_paged_group_over_an_index_scan_is_planned_by_the_slot_based_engine(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """A `$group` (or `$count`) over a paged index scan is `GROUP` over the
    `LIMIT` and `SKIP` of an `IXSCAN`: under a `FETCH` and the group's
    dependency projection when it reads a field, bare (no `FETCH`, the keys
    alone) when it reads none, whose `$count` examined the documents this
    server fetched (mongod 8.2.11, 2026-12-15)."""
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)
    assert _slots(rust_mongo, pipeline) == _slots(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"x": 1}}, {"$limit": 5}, {"$skip": 9}, {"$group": {"_id": "$x"}}],
        [{"$sort": {"x": 1}}, {"$limit": 5}, {"$skip": 9}, {"$count": "n"}],
        [{"$sort": {"x": 1}}, {"$limit": 5}, {"$skip": 2}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"x": 1}}, {"$limit": 5}, {"$skip": 2}, {"$count": "n"}],
        [
            {"$sort": {"x": 1}},
            {"$limit": 5},
            {"$skip": 2},
            {"$group": {"_id": "$x", "s": {"$sum": "$y"}}},
        ],
        [{"$sort": {"x": 1}}, {"$limit": 5}, {"$group": {"_id": "$x"}}],
        [{"$sort": {"x": 1}}, {"$limit": 5}, {"$count": "n"}],
        [{"$sort": {"x": -1}}, {"$limit": 5}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"x": 1}}, {"$limit": 5}, {"$group": {"_id": "$y", "s": {"$sum": "$x"}}}],
    ],
)
def test_a_paged_group_over_a_sort_is_planned_by_the_slot_based_engine(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """A `$group` (or `$count`) over a `$sort` with a limit is `GROUP` over
    the `SKIP` over the `SORT` whose top-k is the limit and skip together,
    the scan reading the sort's fields and the group's, and the sort
    carrying the group's (mongod 8.2.11, 2026-12-15)."""
    if any("$skip" in st for st in pipeline) and any("$limit" in st for st in pipeline):
        only_on(
            "x86_64",
            why="mongod numbers the skip's slot before the limit's on x86_64 (Linux 8.2.12), "
            "the limit's first on arm64 (Linux and macOS 8.2.11); Linux x86_64 is the exemplar",
        )
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)
    assert _slots(rust_mongo, pipeline) == _slots(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {"y": {"$in": [1, 3]}}}, {"$limit": 5}, {"$skip": 2}, {"$count": "n"}],
        [{"$match": {"y": {"$in": [1, 3]}}}, {"$limit": 5}, {"$count": "n"}],
        [{"$match": {"y": {"$in": [1, 3, 5]}}}, {"$skip": 5}, {"$count": "n"}],
        [{"$match": {"y": 3}}, {"$limit": 5}, {"$skip": 2}, {"$group": {"_id": "$$ROOT"}}],
        [{"$match": {"y": 3}}, {"$limit": 5}, {"$group": {"_id": "$y", "d": {"$push": "$$ROOT"}}}],
        [{"$match": {"y": 3}}, {"$skip": 2}, {"$group": {"_id": "$$ROOT"}}],
        [{"$match": {"y": 3}}, {"$limit": 5}, {"$skip": 2}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"y": 1}}, {"$limit": 5}, {"$group": {"_id": "$x", "s": {"$sum": "$y"}}}],
        [{"$sort": {"y": 1}}, {"$skip": 3}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"y": 1}}, {"$skip": 3}, {"$count": "n"}],
        [{"$sort": {"y": 1}}, {"$group": {"_id": "$x", "s": {"$sum": "$y"}}}],
        [{"$match": {"y": 2}}, {"$sort": {"x": 1}}, {"$group": {"_id": "$x"}}],
        [{"$match": {"y": 2}}, {"$sort": {"x": 1}}, {"$limit": 3}, {"$group": {"_id": "$x"}}],
        [{"$match": {"y": 2}}, {"$sort": {"x": 1}}, {"$skip": 3}, {"$count": "n"}],
        [{"$sort": {"x": 1}}, {"$skip": 2}, {"$group": {"_id": "$x"}}],
        [{"$sort": {"x": 1}}, {"$group": {"_id": "$x"}}],
        [{"$sort": {"x": -1}}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"x": 1, "y": 1}}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"x": 1}}, {"$count": "n"}],
        [{"$sort": {"x": 1}}, {"$skip": 2}, {"$count": "n"}],
    ],
)
def test_a_group_over_the_other_shapes_of_a_paged_scan_or_a_sort(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """A count over an index scan of several intervals, a group that reads
    each document whole over a paged scan, a covered paged scan, a sort the
    index serves, a blocking sort over an index scan and a sort with no
    limit, whose group has a projection under the sort when it keeps the
    sort's keys (mongod 8.2.11, 2026-12-16)."""
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)
    assert _slots(rust_mongo, pipeline) == _slots(mongod, pipeline)


@pytest.mark.backlog_fixed("RM-10022")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"y": -1}}, {"$count": "n"}],
        [{"$sort": {"y": -1}}, {"$limit": 5}, {"$count": "n"}],
        [{"$sort": {"y": -1}}, {"$skip": 5}, {"$count": "n"}],
        [{"$sort": {"y": -1}}, {"$skip": 2}, {"$limit": 5}, {"$count": "n"}],
        [{"$match": {"y": {"$gt": 2}}}, {"$sort": {"y": -1}}, {"$count": "n"}],
        [{"$match": {"y": {"$in": [1, 3]}}}, {"$sort": {"y": -1}}, {"$count": "n"}],
        [{"$sort": {"y": -1}}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"y": -1}}, {"$limit": 5}, {"$group": {"_id": "$y"}}],
        [{"$sort": {"x": 1}}, {"$group": {"_id": "$$ROOT"}}],
        [{"$sort": {"x": -1}}, {"$group": {"_id": "$$ROOT"}}],
        [{"$sort": {"x": 1}}, {"$skip": 3}, {"$group": {"_id": "$$ROOT"}}],
        [{"$sort": {"y": 1}}, {"$limit": 4}, {"$group": {"_id": "$$ROOT"}}],
        [{"$sort": {"x": 1}}, {"$limit": 3}, {"$group": {"_id": "$$ROOT"}}],
        [{"$sort": {"x": 1}}, {"$group": {"_id": None, "d": {"$push": "$$ROOT"}}}],
        [{"$match": {"y": 2}}, {"$sort": {"x": 1}}, {"$limit": 3}, {"$group": {"_id": "$$ROOT"}}],
    ],
)
def test_a_count_over_a_backward_index_or_a_whole_document_group_over_a_sort(
    rust_mongo: Any, mongod: Any, pipeline: list
) -> None:
    """A `$count` over an index read backward has no `FETCH` (a `COUNT_SCAN`
    unpaged, a bare `IXSCAN` under its skip and limit paged), and a group
    that reads each document whole carries the record through its sort
    (mongod 8.2.11, 2026-12-16)."""
    assert _plan(rust_mongo, pipeline) == _plan(mongod, pipeline)
    assert _slots(rust_mongo, pipeline) == _slots(mongod, pipeline)
