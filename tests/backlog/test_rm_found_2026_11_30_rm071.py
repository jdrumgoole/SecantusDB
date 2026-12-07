"""A gap found on 2026-11-30 working RM-071."""

from __future__ import annotations

import re
from typing import Any

import pytest

FILTERS = [
    {"$and": [{"a": {"$in": [2, 1]}}, {"a": {"$in": [4, 3]}}]},
    {"$or": [{"a": {"$in": [2, 1]}}, {"a": {"$gt": 9}}]},
    {"$and": [{"a": {"$in": ["b", 2, None]}}, {"a": {"$in": [4, "a", 3]}}]},
]


MORE = [
    {"$or": [{"a": {"$in": [2, 1]}}, {"b": 3}]},
    {"$or": [{"a": {"$in": ["b", 2, None]}}, {"b": 3}]},
    {"$or": [{"a": {"$in": [2, 1]}}, {"b": {"$in": [4, 3]}}]},
    {"$and": [{"a": {"$in": [2, 1]}}, {"b": {"$in": [4, 3]}}]},
    {"a": {"$in": [2, 1]}, "b": {"$in": [4, 3]}, "c": 1},
    {"$nor": [{"a": {"$in": [2, 1]}}]},
    {"$and": [{"a": {"$in": [2, 1]}}, {"a": {"$in": [5, 3]}}, {"b": {"$in": [9, 8]}}]},
]


def _lists(client: Any, filters: list[Any] = FILTERS) -> Any:
    coll = client["rm_inlist_order"]["c"]
    coll.drop()
    coll.insert_many([{"a": i} for i in range(5)])
    out = []
    for f in filters:
        ex = coll.database.command(
            "aggregate", "c", pipeline=[{"$match": f}, {"$count": "n"}], explain=True
        )
        planner = ex.get("queryPlanner") or ex["stages"][0]["$cursor"]["queryPlanner"]
        out.append(re.findall(r"InList\([^)]*\)", str(planner["winningPlan"])))
    return out


@pytest.mark.backlog_fixed("RM-900")
def test_an_in_list_is_printed_in_the_order_canonicalising_left_it(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 printed `InList(1 2)` and `InList(3 4)` for the first
    filter, `InList(1 2)` for the second, and the third's two lists in the
    command's own order."""
    assert _lists(rust_mongo) == _lists(mongod)


@pytest.mark.backlog_fixed("RM-900")
def test_an_in_list_under_an_or_or_paired_on_its_path_prints_sorted(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 sorts every list beneath an `$or`, mixed types too,
    and in an `$and` only two lists on one path with the same types; a
    lone list under a `$nor` keeps its order (measured 2026-12-07)."""
    assert _lists(rust_mongo, MORE) == _lists(mongod, MORE)
