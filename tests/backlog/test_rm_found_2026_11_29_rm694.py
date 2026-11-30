"""Gap tests found while working RM-694 (2026-11-29): queries with a
contained `$or` the Rust MongoDB server plans differently from mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on
from tests.backlog.test_rm_found_2026_11_08_rm341 import _entries

TWO_ORS = {"$and": [{"$or": [{"a": 3}, {"b": 5}]}, {"$or": [{"c": 1}, {"c": {"$gt": 5}}]}]}


def _scans(stage: Any) -> list:
    if not isinstance(stage, dict):
        return []
    if stage.get("stage") == "IXSCAN":
        return [stage["indexName"]]
    out = []
    for child in [stage.get("inputStage"), *stage.get("inputStages", [])]:
        out += _scans(child)
    return out


@pytest.mark.backlog("RM-894")
def test_two_ors_cache_mongods_plan_over_compound_indexes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 caches `OR(a_1, b_1)` under a FETCH filtering the second
    `$or` for TWO_ORS over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1`; this server
    caches an `OR` of `OR`s over the compound indexes, the second `$or` pushed
    into each branch."""
    indexes = ["a", "b", [("a", 1), ("c", 1)], [("b", 1), ("c", 1)]]

    def plans(client: Any) -> list:
        entries = _entries(client, indexes, lambda col: col.find(TWO_ORS))
        return [_scans(e.get("cachedPlan")) for e in entries]

    assert plans(mongod) == [["a_1", "b_1"]]
    assert plans(rust_mongo) == plans(mongod)


@pytest.mark.backlog("RM-894")
def test_two_ors_over_single_field_indexes_are_cached(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 caches an entry for TWO_ORS over `a_1`, `b_1` and `c_1`
    (`OR(a_1, b_1)`, sized 5188 on macOS arm64); this server caches none."""

    def plans(client: Any) -> list:
        entries = _entries(client, ["a", "b", "c"], lambda col: col.find(TWO_ORS))
        return [_scans(e.get("cachedPlan")) for e in entries]

    assert plans(mongod) == [["a_1", "b_1"]]
    assert plans(rust_mongo) == plans(mongod)


@pytest.mark.backlog("RM-894")
def test_two_ors_entry_reports_mongods_size(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 sizes TWO_ORS's entry over `a_1`, `b_1`, `a_1_c_1` and
    `b_1_c_1` at 9682 on macOS arm64; this server leaves the field out of
    the entry it caches."""
    only_on("darwin", why="RM-341 sizes entries with macOS arm64's layout")
    only_on("arm64", why="RM-341 sizes entries with macOS arm64's layout")
    indexes = ["a", "b", [("a", 1), ("c", 1)], [("b", 1), ("c", 1)]]

    def sizes(client: Any) -> list:
        entries = _entries(client, indexes, lambda col: col.find(TWO_ORS))
        return [e.get("estimatedSizeBytes") for e in entries]

    assert sizes(mongod) == [9682]
    assert sizes(rust_mongo) == sizes(mongod)


@pytest.mark.backlog("RM-899")
def test_or_branch_combinations_are_tried_in_lockstep(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 (`internalQueryEnumerationPreferLockstepOrEnumeration`
    is true) advances every branch of a contained `$or` together before it
    tries the other combinations, so three branches of two predicates each
    try the plan of three AND_SORTEDs within its cap of ten; this server
    advances the first branch fastest and never reaches it."""
    q = {"$or": [{"a": 0, "b": 2}, {"c": 2, "d": 2}, {"b": 2, "t": 1}], "e": None}

    def intersections(stage: dict) -> int:
        children = [stage.get("inputStage"), *stage.get("inputStages", [])]
        return (stage["stage"] == "AND_SORTED") + sum(intersections(c) for c in children if c)

    def tried(client: Any) -> list:
        client.drop_database("rm694_lockstep")
        col = client.rm694_lockstep.c
        col.insert_many(
            [
                {"a": i % 10, "b": (i // 10) % 10, "c": i % 7, "d": i % 11, "t": i % 4}
                for i in range(2000)
            ]
        )
        for key in "abcdt":
            col.create_index(key)
        for _ in range(2):
            list(col.find(q))
        return [
            sorted(intersections(p["executionStages"]) for p in e["creationExecStats"])
            for e in col.aggregate([{"$planCacheStats": {}}])
        ]

    assert tried(mongod) == [[0, 0, 0, 0, 0, 1, 1, 1, 1, 3]]
    assert tried(rust_mongo) == tried(mongod)


@pytest.mark.backlog("RM-694")
def test_an_or_branch_with_several_indexed_predicates_reports_its_size(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 sizes an entry whose `$or` branch has several predicates
    on fields of the index it reads (9026, 6744 and 9632 on macOS arm64,
    measured 2026-11-29); this server leaves `estimatedSizeBytes` out."""
    only_on("darwin", why="RM-341 sizes entries with macOS arm64's layout")
    only_on("arm64", why="RM-341 sizes entries with macOS arm64's layout")
    cases = [
        ({"a": 3, "b": 5}, 9026),
        ({"a": {"$gt": 3, "$lt": 5}}, 6744),
        ({"a": 3, "b": {"$gt": 2, "$lt": 8}}, 9632),
    ]

    def sizes(client: Any) -> list:
        client.drop_database("rm694_branch")
        col = client.rm694_branch.c
        col.insert_many(
            [{"_id": i, "a": i % 10, "b": (i // 10) % 10, "c": i % 7} for i in range(2000)]
        )
        for keys in ([("a", 1), ("b", 1)], "a", "c", "b"):
            col.create_index(keys)
        out = []
        for branch, _ in cases:
            client.rm694_branch.command("planCacheClear", "c")
            for _ in range(2):
                list(col.find({"$or": [branch, {"c": 5}], "e": None}))
            out.append(
                [e.get("estimatedSizeBytes") for e in col.aggregate([{"$planCacheStats": {}}])]
            )
        return out

    assert sizes(mongod) == [[size] for _, size in cases]
    assert sizes(rust_mongo) == sizes(mongod)
