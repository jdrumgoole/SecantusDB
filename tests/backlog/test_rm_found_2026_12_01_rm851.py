"""How mongod 8.2.11 plans an `$or` beside other clauses, found while closing
RM-851 (2026-12-01)."""

from __future__ import annotations

from typing import Any

import pytest


def _shape(stage: dict) -> list:
    """A plan as nested lists: each stage, its index and its filter."""
    children = [stage["inputStage"]] if "inputStage" in stage else stage.get("inputStages", [])
    return [
        stage["stage"],
        stage.get("indexName"),
        stage.get("filter"),
        [_shape(c) for c in children],
    ]


def _plans(client: Any, indexes: str, query: dict) -> tuple[list, list]:
    """Every plan `explain` lists, the winner first, and the `_id`s found."""
    client.drop_database("rm851")
    col = client.rm851.c
    col.insert_many(
        [
            {
                "_id": i,
                "a": i % 100,
                "b": (i // 20) % 100,
                "c": i % 7,
                "d": i % 11,
                "e": i % 13,
                "f": i % 17,
            }
            for i in range(2000)
        ]
    )
    for key in indexes:
        col.create_index(key)
    planner = client.rm851.command(
        "explain", {"find": "c", "filter": query}, verbosity="queryPlanner"
    )["queryPlanner"]
    listed = [planner["winningPlan"], *planner["rejectedPlans"]]
    return [_shape(p) for p in listed], [d["_id"] for d in col.find(query)]


def _indexes(plan: list) -> list:
    return [plan[1]] if plan[1] else [ix for child in plan[3] for ix in _indexes(child)]


@pytest.mark.backlog_fixed("RM-851")
@pytest.mark.parametrize(
    "query",
    [
        # The second `$or` wins.
        {
            "$and": [
                {"$or": [{"a": {"$gte": 0}}, {"b": 1}]},
                {"$or": [{"c": 100}, {"d": 100}]},
            ]
        },
        # Its branches' order by path is not the canonical one, and the
        # documents it rejects are many: the recheck must not be lost.
        {
            "$and": [
                {"$or": [{"a": {"$gt": 90}}, {"b": 1}]},
                {"$or": [{"c": 3}, {"d": 4}]},
            ]
        },
        {
            "$and": [
                {"$or": [{"a": 1}, {"b": 2}]},
                {"$or": [{"c": 3}, {"d": 4}]},
                {"$or": [{"e": 1}, {"f": 2}]},
            ]
        },
        # Several clauses rechecked, in the order of their paths.
        {"$or": [{"a": 1}, {"b": 2}], "c": {"$gt": 1}, "e": {"$lt": 9}},
    ],
)
def test_each_or_is_planned_and_the_rest_rechecked(
    rust_mongo: Any, mongod: Any, query: dict
) -> None:
    """Each `$or` is a plan of its own, the other clauses rechecked above it
    by path; this server planned the first only, and left a rechecked `$or`
    in the canonical order."""
    assert _plans(rust_mongo, "abcdef", query) == _plans(mongod, "abcdef", query)


@pytest.mark.backlog_fixed("RM-851")
@pytest.mark.parametrize("indexes", ["abc", "cab"])
def test_an_or_wins_a_tie_with_one_index(rust_mongo: Any, mongod: Any, indexes: str) -> None:
    """mongod tries the `$or`'s plans before those of one index, so where the
    trial ties it reads `a_1` and `b_1`, whatever order the indexes were
    made in; this server read `c_1` and returned another order."""
    query = {"$or": [{"a": {"$gte": 0}}, {"b": {"$gte": 0}}], "c": {"$gte": 0}}
    plans, ids = _plans(mongod, indexes, query)
    assert [_indexes(p) for p in plans] == [["a_1", "b_1"], ["c_1"]]
    assert _plans(rust_mongo, indexes, query) == (plans, ids)


@pytest.mark.backlog_fixed("RM-987")
def test_a_shared_inexact_or_scan_has_a_fetch_of_its_own(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 rechecks an `$or` whose branches share one inexact scan
    in a FETCH of its own, under the FETCH of the other clauses; this server
    had one FETCH."""
    query = {"$or": [{"a": None}, {"a": {"$gt": 95}}], "c": {"$lt": 5}, "b": {"$gt": 1}}
    assert _plans(rust_mongo, "ac", query) == _plans(mongod, "ac", query)


@pytest.mark.backlog_fixed("RM-988")
def test_an_intersection_rechecks_its_own_clauses_first(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's FETCH over an `AND_SORTED` lists the clauses the scans
    were assigned before the rest; this server kept the canonical order."""
    query = {"$or": [{"a": 1}, {"b": 2}], "e": 3, "f": 4}
    assert _plans(rust_mongo, "abef", query) == _plans(mongod, "abef", query)
